use crate::{block::ALIGN, block::FreeList, block::need_for};
use core::alloc::Layout;
use heap_api::{
    AllocError, BARRIER_CHUNK_MASK, BARRIER_CHUNK_SIZE, BARRIER_HEADER_SIZE,
    BARRIER_REMEMBERED_OFFSET, CellRef, GcHost, HeapPtr, HeapStats, ObjectAddr,
    PAGE_FROM_INTERESTING, PAGE_HAS_REMEMBERED, PAGE_MARKING, PAGE_TO_INTERESTING, PAGE_YOUNG,
};
use heap_utils::MMapBuffer;
use std::{
    collections::VecDeque, sync::Arc, sync::Mutex, sync::atomic::AtomicU8, sync::atomic::AtomicU64,
    sync::atomic::AtomicUsize, sync::atomic::Ordering,
};

pub const CHUNK_SIZE: usize = BARRIER_CHUNK_SIZE;
pub const HEADER_SIZE: usize = BARRIER_HEADER_SIZE;

const SWEPT: u8 = 0;
const PENDING: u8 = 1;
const SWEEPING: u8 = 2;
const READY_PROBE: usize = 8;
const REMEMBERED_WORDS: usize = 512;
const MARK_WORDS: usize = 256;
const NO_LIVE: usize = usize::MAX;

#[repr(C)]
pub struct ChunkHeader {
    /// Page flags at offset 0.
    flags: AtomicU64,
    /// Remembered bits, 8-byte slots (old chunks only).
    remembered: [AtomicU64; REMEMBERED_WORDS],
    /// Mark bits, 16-byte granules.
    mark: [AtomicU64; MARK_WORDS],
    _pad: [u8; HEADER_SIZE - 8 - REMEMBERED_WORDS * 8 - MARK_WORDS * 8],
}

const _: () = {
    assert!(size_of::<ChunkHeader>() == HEADER_SIZE);
    assert!(core::mem::offset_of!(ChunkHeader, flags) == 0);
    assert!(core::mem::offset_of!(ChunkHeader, remembered) == BARRIER_REMEMBERED_OFFSET);
    assert!(HEADER_SIZE.is_multiple_of(ALIGN) && (CHUNK_SIZE - HEADER_SIZE).is_multiple_of(ALIGN));
    assert!(REMEMBERED_WORDS * 64 * 8 >= CHUNK_SIZE - HEADER_SIZE);
    assert!(MARK_WORDS * 64 * 16 >= CHUNK_SIZE - HEADER_SIZE);
};

impl ChunkHeader {
    #[inline(always)]
    pub fn object_base(&self) -> usize {
        self as *const Self as usize + HEADER_SIZE
    }

    #[inline(always)]
    pub fn young(&self) -> bool {
        self.flags.load(Ordering::Acquire) & PAGE_YOUNG != 0
    }

    #[inline(always)]
    pub fn has_remembered(&self) -> bool {
        self.flags.load(Ordering::Acquire) & PAGE_HAS_REMEMBERED != 0
    }

    #[inline(always)]
    pub fn remember(&self, slot_addr: usize) {
        let bit = (slot_addr - self.object_base()) >> 3;
        debug_assert!(slot_addr >= self.object_base() && slot_addr & 0b111 == 0);
        let mask = 1u64 << (bit & 63);
        let slot = &self.remembered[bit >> 6];
        if slot.load(Ordering::Relaxed) & mask == 0 {
            slot.fetch_or(mask, Ordering::Release);
            if self.flags.load(Ordering::Relaxed) & PAGE_HAS_REMEMBERED == 0 {
                self.flags.fetch_or(PAGE_HAS_REMEMBERED, Ordering::Release);
            }
        }
    }

    pub fn clear_remembered(&self) {
        if !self.has_remembered() {
            return;
        }
        for w in &self.remembered {
            w.store(0, Ordering::Release);
        }
        self.flags
            .fetch_and(!PAGE_HAS_REMEMBERED, Ordering::Release);
    }

    pub fn mark_set(&self, addr: usize) -> bool {
        let bit = (addr - self.object_base()) >> 4;
        debug_assert!(addr >= self.object_base() && addr & 0b1111 == 0);
        let mask = 1u64 << (bit & 63);
        let word = &self.mark[bit >> 6];
        if word.load(Ordering::Relaxed) & mask != 0 {
            return false;
        }
        word.fetch_or(mask, Ordering::AcqRel) & mask == 0
    }

    pub fn mark_is_set(&self, addr: usize) -> bool {
        let bit = (addr - self.object_base()) >> 4;
        self.mark[bit >> 6].load(Ordering::Acquire) & (1u64 << (bit & 63)) != 0
    }

    pub fn clear_mark(&self) {
        for w in &self.mark {
            w.store(0, Ordering::Release);
        }
    }

    pub fn remembered_iter(&self, usable: usize) -> impl Iterator<Item = usize> + '_ {
        HeaderBits::new(&self.remembered, self.object_base(), 3, usable >> 3)
    }

    pub fn mark_iter(&self, usable: usize) -> impl Iterator<Item = usize> + '_ {
        HeaderBits::new(&self.mark, self.object_base(), 4, usable >> 4)
    }
}

/// `CHUNK_SIZE`-aligned virtual reservation backing all chunks.
#[derive(Clone, Copy)]
pub struct Reservation {
    base: usize,
    size: usize,
}

impl Reservation {
    #[inline(always)]
    pub fn contains(&self, addr: usize) -> bool {
        addr >= self.base && addr < self.base + self.size
    }

    #[inline(always)]
    pub fn header(&self, addr: usize) -> &ChunkHeader {
        debug_assert!(self.contains(addr) && self.base & (CHUNK_SIZE - 1) == 0);
        unsafe { &*((addr & BARRIER_CHUNK_MASK) as *const ChunkHeader) }
    }

    #[inline(always)]
    pub fn object(&self, addr: usize) -> ObjectAddr {
        debug_assert!(self.contains(addr) && addr.is_multiple_of(ALIGN));
        unsafe { ObjectAddr::from_addr(addr) }
    }

    #[inline(always)]
    pub fn cell(&self, addr: usize) -> CellRef {
        debug_assert!(self.contains(addr));
        unsafe { CellRef::from_addr(addr) }
    }
}

struct HeaderBits<'a> {
    words: &'a [AtomicU64],
    base: usize,
    shift: u32,
    word: usize,
    bits: u64,
    limit: usize,
}

impl<'a> HeaderBits<'a> {
    fn new(words: &'a [AtomicU64], base: usize, shift: u32, limit: usize) -> Self {
        Self {
            words,
            base,
            shift,
            word: 0,
            bits: 0,
            limit,
        }
    }
}

impl Iterator for HeaderBits<'_> {
    type Item = usize;

    fn next(&mut self) -> Option<usize> {
        loop {
            if self.bits != 0 {
                let bit = self.bits.trailing_zeros() as usize;
                self.bits &= self.bits - 1;
                let index = ((self.word - 1) << 6) + bit;
                if index < self.limit {
                    return Some(self.base + (index << self.shift));
                }
                continue;
            }
            if self.word >= self.words.len() {
                return None;
            }
            self.bits = self.words[self.word].load(Ordering::Acquire);
            self.word += 1;
        }
    }
}

pub struct Chunk {
    index: usize,
    base: HeapPtr<u8>,
    header: HeapPtr<ChunkHeader>,
    pub object_base: HeapPtr<u8>,
    size: usize,
    /// Lock-free bump cursor (young chunks only).
    cursor: AtomicUsize,
    /// Free list (old chunks only).
    free: Mutex<FreeList>,
    free_bytes: AtomicUsize,
    state: AtomicU8,
}

impl Chunk {
    fn new(
        index: usize,
        base: HeapPtr<u8>,
        size: usize,
        young: bool,
        init_free: bool,
        marking: bool,
    ) -> Self {
        let header = base.cast::<ChunkHeader>();
        let hdr = unsafe { header.as_ref() };
        let object_base = unsafe { base.offset(HEADER_SIZE) };
        let usable = size - HEADER_SIZE;
        let (free, free_bytes) = if young {
            // Young chunks are bump-only and skip zeroing unused bitmaps.
            hdr.flags
                .store(PAGE_YOUNG | PAGE_TO_INTERESTING, Ordering::Release);
            (FreeList::full(0), 0)
        } else {
            for w in &hdr.remembered {
                w.store(0, Ordering::Release);
            }
            hdr.clear_mark();
            let mut flags = PAGE_FROM_INTERESTING;
            if marking {
                flags |= PAGE_MARKING | PAGE_TO_INTERESTING;
            }
            hdr.flags.store(flags, Ordering::Release);
            if init_free {
                (FreeList::covering(object_base, usable), usable)
            } else {
                (FreeList::full(0), 0)
            }
        };
        Self {
            index,
            base,
            header,
            object_base,
            size,
            cursor: AtomicUsize::new(0),
            free: Mutex::new(free),
            free_bytes: AtomicUsize::new(free_bytes),
            state: AtomicU8::new(SWEPT),
        }
    }

    pub fn header(&self) -> &ChunkHeader {
        unsafe { self.header.as_ref() }
    }

    pub fn object_size(&self) -> usize {
        self.size - HEADER_SIZE
    }

    pub fn is_young(&self) -> bool {
        self.header().young()
    }

    fn bump_young(&self, min_size: usize, max_size: usize) -> Option<(HeapPtr<u8>, usize)> {
        let limit = self.object_size();
        let mut cur = self.cursor.load(Ordering::Relaxed);
        loop {
            let avail = limit.saturating_sub(cur);
            if avail < min_size {
                return None;
            }
            let take = avail.min(max_size);
            match self.cursor.compare_exchange_weak(
                cur,
                cur + take,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some((unsafe { self.object_base.offset(cur) }, take)),
                Err(actual) => cur = actual,
            }
        }
    }
}

struct ChunkTable {
    slots: Vec<Option<Arc<Chunk>>>,
    pooled: Vec<usize>,
    carved: usize,
}

/// Chunked heap with bump-only young chunks and free-list old chunks.
/// Lock order: `young_active` -> `table` -> `ready_old` -> `chunk.free`.
pub struct ChunkedHeap {
    buffer: MMapBuffer,
    pub chunk_size: usize,
    young_active: Mutex<Option<Arc<Chunk>>>,
    table: Mutex<ChunkTable>,
    ready_old: Mutex<VecDeque<Arc<Chunk>>>,
    pending_chunks: AtomicUsize,
    sweep_live: AtomicUsize,
    completed_live: AtomicUsize,
    pub young_chunks: AtomicUsize,
}

impl ChunkedHeap {
    pub fn new(reserve: usize) -> Result<Self, AllocError> {
        let buffer = MMapBuffer::new_aligned(reserve, CHUNK_SIZE)?;
        debug_assert_eq!(buffer.start().addr() & (CHUNK_SIZE - 1), 0);
        let chunk_size = CHUNK_SIZE.min(buffer.size());
        let slots = buffer.size().div_ceil(chunk_size);
        Ok(Self {
            buffer,
            chunk_size,
            young_active: Mutex::new(None),
            table: Mutex::new(ChunkTable {
                slots: (0..slots).map(|_| None).collect(),
                pooled: Vec::new(),
                carved: 0,
            }),
            ready_old: Mutex::new(VecDeque::new()),
            pending_chunks: AtomicUsize::new(0),
            sweep_live: AtomicUsize::new(0),
            completed_live: AtomicUsize::new(NO_LIVE),
            young_chunks: AtomicUsize::new(0),
        })
    }

    pub fn reservation(&self) -> Reservation {
        Reservation {
            base: self.buffer.start().addr(),
            size: self.buffer.size(),
        }
    }

    pub fn reserve_size(&self) -> usize {
        self.buffer.size()
    }

    pub fn allocate_young_tlab(
        &self,
        min_size: usize,
        max_size: usize,
    ) -> Option<(HeapPtr<u8>, usize)> {
        let mut active = self.young_active.lock().unwrap();
        if let Some(chunk) = active.as_ref()
            && let Some(span) = chunk.bump_young(min_size, max_size)
        {
            return Some(span);
        }
        let chunk = self.activate_chunk(&mut self.table.lock().unwrap(), true, false, false)?;
        let span = chunk.bump_young(min_size, max_size)?;
        *active = Some(chunk);
        Some(span)
    }

    pub fn allocate_old(
        &self,
        layout: Layout,
        allow_claim: bool,
        marking: bool,
    ) -> (Option<HeapPtr<u8>>, Option<Arc<Chunk>>) {
        let need = need_for(layout);
        {
            let mut ready = self.ready_old.lock().unwrap();
            let mut deferred = Vec::new();
            let mut found = None;
            for _ in 0..READY_PROBE {
                let Some(chunk) = ready.pop_front() else {
                    break;
                };
                if chunk.state.load(Ordering::Acquire) == SWEPT
                    && chunk.free_bytes.load(Ordering::Relaxed) >= need
                {
                    let mut free = chunk.free.lock().unwrap();
                    let ptr = free.allocate(layout);
                    chunk.free_bytes.store(free.free_bytes, Ordering::Relaxed);
                    drop(free);
                    if ptr.is_some() {
                        if chunk.free_bytes.load(Ordering::Relaxed) > 0 {
                            ready.push_back(chunk);
                        }
                        found = ptr;
                        break;
                    }
                }
                deferred.push(chunk);
            }
            for chunk in deferred {
                if chunk.free_bytes.load(Ordering::Relaxed) > 0 {
                    ready.push_back(chunk);
                }
            }
            if found.is_some() {
                return (found, None);
            }
        }
        if let Some(chunk) =
            self.activate_chunk(&mut self.table.lock().unwrap(), false, true, marking)
        {
            let mut free = chunk.free.lock().unwrap();
            let ptr = free.allocate(layout);
            chunk.free_bytes.store(free.free_bytes, Ordering::Relaxed);
            drop(free);
            if chunk.free_bytes.load(Ordering::Relaxed) > 0 {
                self.ready_old.lock().unwrap().push_back(chunk);
            }
            if ptr.is_some() {
                return (ptr, None);
            }
        }
        (None, allow_claim.then(|| self.claim_pending()).flatten())
    }

    pub fn dirty_remembered_chunks(&self) -> Vec<Arc<Chunk>> {
        self.table
            .lock()
            .unwrap()
            .slots
            .iter()
            .flatten()
            .filter(|c| !c.is_young() && c.header().has_remembered())
            .cloned()
            .collect()
    }

    pub fn clear_remembered_sets(&self) {
        for chunk in self.table.lock().unwrap().slots.iter().flatten() {
            if !chunk.is_young() {
                chunk.header().clear_remembered();
            }
        }
    }

    pub fn clear_marks(&self) {
        for chunk in self.table.lock().unwrap().slots.iter().flatten() {
            chunk.header().clear_mark();
        }
    }

    pub fn young_indices(&self) -> Vec<usize> {
        self.table
            .lock()
            .unwrap()
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| slot.as_ref().filter(|c| c.is_young()).map(|_| i))
            .collect()
    }

    pub fn remove_chunks(&self, indices: &[usize]) {
        *self.young_active.lock().unwrap() = None;
        let mut table = self.table.lock().unwrap();
        for &index in indices {
            let removed = table.slots[index].take().unwrap();
            debug_assert!(removed.is_young());
            self.young_chunks.fetch_sub(1, Ordering::Relaxed);
            table.pooled.push(index);
        }
    }

    /// Convert any remaining young chunks to old under STW so sweeping only sees old chunks.
    /// Returns `true` if any young chunks were converted.
    pub fn promote_young_to_old(&self, marking: bool) -> bool {
        *self.young_active.lock().unwrap() = None;
        let flags = if marking {
            PAGE_FROM_INTERESTING | PAGE_MARKING | PAGE_TO_INTERESTING
        } else {
            PAGE_FROM_INTERESTING
        };
        let mut promoted = false;
        for chunk in self.table.lock().unwrap().slots.iter().flatten() {
            if chunk.is_young() {
                let hdr = chunk.header();
                for w in &hdr.remembered {
                    w.store(0, Ordering::Release);
                }
                hdr.clear_mark();
                hdr.flags.store(flags, Ordering::Release);
                self.young_chunks.fetch_sub(1, Ordering::Relaxed);
                promoted = true;
            }
        }
        promoted
    }

    pub fn set_marking(&self, enabled: bool) {
        let bits = PAGE_MARKING | PAGE_TO_INTERESTING;
        for chunk in self.table.lock().unwrap().slots.iter().flatten() {
            if !chunk.is_young() {
                if enabled {
                    chunk.header().flags.fetch_or(bits, Ordering::Release);
                } else {
                    chunk.header().flags.fetch_and(!bits, Ordering::Release);
                }
            }
        }
    }

    pub fn activate_promotion_chunk(&self, marking: bool) -> Option<Arc<Chunk>> {
        self.activate_chunk(&mut self.table.lock().unwrap(), false, false, marking)
    }

    pub fn finish_promotion(&self, chunk: &Arc<Chunk>, cursor: usize) {
        let remainder = chunk.object_size() - cursor;
        let free = if remainder >= 2 * ALIGN {
            FreeList::from_promotion(
                unsafe { chunk.object_base.offset(cursor) },
                remainder,
                cursor,
            )
        } else {
            FreeList::full(chunk.object_size())
        };
        chunk.free_bytes.store(free.free_bytes, Ordering::Relaxed);
        *chunk.free.lock().unwrap() = free;
        if chunk.free_bytes.load(Ordering::Relaxed) > 0 {
            self.ready_old.lock().unwrap().push_back(Arc::clone(chunk));
        }
    }

    pub fn stats(&self) -> HeapStats {
        let (mut used, mut free, mut capacity) = (0, 0, 0);
        for chunk in self.table.lock().unwrap().slots.iter().flatten() {
            let cap = chunk.object_size();
            capacity += cap;
            if chunk.is_young() {
                let cur = chunk.cursor.load(Ordering::Relaxed).min(cap);
                used += cur;
                free += cap - cur;
            } else {
                let list = chunk.free.lock().unwrap();
                used += list.live_bytes;
                free += list.free_bytes;
            }
        }
        HeapStats {
            used,
            capacity,
            free,
        }
    }

    pub fn active_chunks(&self) -> usize {
        let table = self.table.lock().unwrap();
        table.carved - table.pooled.len()
    }

    pub fn available_chunks(&self) -> usize {
        let table = self.table.lock().unwrap();
        table.pooled.len() + (table.slots.len() - table.carved)
    }

    pub fn pending_chunks(&self) -> usize {
        self.pending_chunks.load(Ordering::Relaxed)
    }

    pub fn in_heap(&self, addr: usize) -> bool {
        let carved = self.table.lock().unwrap().carved;
        let base = self.buffer.start().addr();
        addr >= base && addr < base + carved * self.chunk_size
    }

    pub fn claim_pending(&self) -> Option<Arc<Chunk>> {
        for chunk in self.table.lock().unwrap().slots.iter().flatten() {
            if chunk.state.load(Ordering::Acquire) == PENDING {
                chunk.state.store(SWEEPING, Ordering::Release);
                return Some(Arc::clone(chunk));
            }
        }
        None
    }

    pub fn any_sweeping(&self) -> bool {
        self.table
            .lock()
            .unwrap()
            .slots
            .iter()
            .flatten()
            .any(|chunk| chunk.state.load(Ordering::Acquire) == SWEEPING)
    }

    pub fn sweep_claimed(chunk: &Chunk, host: &GcHost) -> usize {
        debug_assert!(!chunk.is_young());
        let mut free = chunk.free.lock().unwrap();
        free.sweep(chunk.header(), chunk.object_size(), host);
        chunk.free_bytes.store(free.free_bytes, Ordering::Relaxed);
        chunk.header().clear_mark();
        free.live_bytes
    }

    pub fn publish_swept(&self, chunk: Arc<Chunk>, live: usize) {
        if live == 0 {
            let mut table = self.table.lock().unwrap();
            let index = chunk.index;
            let removed = table.slots[index].take().unwrap();
            self.buffer.decommit(removed.base, removed.size);
            table.pooled.push(index);
        } else {
            chunk.state.store(SWEPT, Ordering::Release);
            if chunk.free_bytes.load(Ordering::Relaxed) > 0 {
                self.ready_old.lock().unwrap().push_back(chunk);
            }
        }
        self.sweep_live.fetch_add(live, Ordering::SeqCst);
        if self.pending_chunks.fetch_sub(1, Ordering::SeqCst) == 1 {
            let total = self.sweep_live.load(Ordering::SeqCst);
            self.completed_live.store(total, Ordering::Release);
        }
    }

    pub fn take_completed_live(&self) -> Option<usize> {
        match self.completed_live.swap(NO_LIVE, Ordering::AcqRel) {
            NO_LIVE => None,
            live => Some(live),
        }
    }

    pub fn flag_all_pending(&self) {
        let table = self.table.lock().unwrap();
        self.ready_old.lock().unwrap().clear();
        let mut count = 0usize;
        for chunk in table.slots.iter().flatten() {
            debug_assert!(!chunk.is_young() && chunk.state.load(Ordering::Acquire) != SWEEPING);
            chunk.state.store(PENDING, Ordering::Release);
            count += 1;
        }
        drop(table);
        self.pending_chunks.store(count, Ordering::Release);
        self.sweep_live.store(0, Ordering::Relaxed);
        self.completed_live
            .store(if count == 0 { 0 } else { NO_LIVE }, Ordering::Release);
    }

    fn activate_chunk(
        &self,
        table: &mut ChunkTable,
        young: bool,
        init_free: bool,
        marking: bool,
    ) -> Option<Arc<Chunk>> {
        let index = match table.pooled.pop() {
            Some(index) => index,
            None if table.carved < table.slots.len() => {
                let index = table.carved;
                table.carved += 1;
                index
            }
            None => return None,
        };
        let offset = index * self.chunk_size;
        let size = self.chunk_size.min(self.buffer.size() - offset);
        let base = self.buffer.region(offset, size);
        let chunk = Arc::new(Chunk::new(index, base, size, young, init_free, marking));
        if young {
            self.young_chunks.fetch_add(1, Ordering::Relaxed);
        }
        table.slots[index] = Some(Arc::clone(&chunk));
        Some(chunk)
    }
}
