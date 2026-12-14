use crate::{block::ALIGN, chunk::CHUNK_SIZE};
use core::alloc::Layout;
use heap_api::{
    AllocError, CellRef, HeapPtr, HeapStats, PAGE_FROM_INTERESTING, PAGE_HAS_REMEMBERED,
    PAGE_LARGE, PAGE_LARGE_MARKED, PAGE_MARKING, PAGE_TO_INTERESTING,
};
use heap_utils::{Bitmap, MMapBuffer};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Objects above this size get a dedicated page instead of a chunk.
pub const LARGE_OBJECT_THRESHOLD: usize = 128 * 1024;
/// Leading header on every large page (aligned to `CHUNK_SIZE`); offset 0 holds
/// `flags: AtomicU64` so the inline write barrier and marker handle large pages
/// identically to chunks.
pub const LARGE_HEADER_SIZE: usize = ALIGN;

pub struct LargePage {
    mapping: MMapBuffer,
    object_size: usize,
    remembered: Bitmap,
}

impl LargePage {
    fn allocate(size: usize, marking: bool) -> Result<Self, AllocError> {
        let total = size.checked_add(LARGE_HEADER_SIZE).ok_or_else(|| {
            AllocError::OutOfMemory(
                Layout::from_size_align(size, ALIGN).expect("large object layout"),
            )
        })?;
        let mapping = MMapBuffer::new_aligned(total, CHUNK_SIZE)?;
        let region = mapping.region(0, total);
        debug_assert_eq!(region.addr() & (CHUNK_SIZE - 1), 0);
        let page = Self {
            mapping,
            object_size: size,
            remembered: Bitmap::new(region.addr() + LARGE_HEADER_SIZE, size, 8),
        };
        let mut flags = PAGE_LARGE | PAGE_FROM_INTERESTING;
        if marking {
            flags |= PAGE_MARKING | PAGE_TO_INTERESTING;
        }
        page.flags().store(flags, Ordering::Release);
        Ok(page)
    }

    #[inline(always)]
    fn flags(&self) -> &AtomicU64 {
        // Safety: offset 0 of every committed `LargePage` holds `flags: AtomicU64`.
        unsafe { &*(self.mapping.start().addr() as *const AtomicU64) }
    }

    #[inline(always)]
    pub fn object_base(&self) -> usize {
        self.mapping.start().addr() + LARGE_HEADER_SIZE
    }

    #[inline(always)]
    pub fn object_base_ptr(&self) -> HeapPtr<u8> {
        unsafe { self.mapping.start().offset(LARGE_HEADER_SIZE) }
    }

    #[inline(always)]
    pub fn remember(&self, slot_addr: usize) {
        debug_assert!(
            slot_addr >= self.object_base()
                && slot_addr < self.object_base() + self.object_size
                && slot_addr & 0b111 == 0
        );
        self.remembered.set(slot_addr);
        let flags = self.flags();
        if flags.load(Ordering::Relaxed) & PAGE_HAS_REMEMBERED == 0 {
            flags.fetch_or(PAGE_HAS_REMEMBERED, Ordering::Release);
        }
    }
}

/// Live large pages, sorted by object address.
pub struct LargeSpace {
    pages: Mutex<Vec<Arc<LargePage>>>,
    bytes: AtomicUsize,
    live: AtomicUsize,
    limit: usize,
}

impl LargeSpace {
    pub fn new(limit: usize) -> Self {
        Self {
            pages: Mutex::new(Vec::new()),
            bytes: AtomicUsize::new(0),
            live: AtomicUsize::new(0),
            limit,
        }
    }

    pub fn allocate(&self, size: usize, marking: bool) -> Result<Arc<LargePage>, AllocError> {
        let layout = Layout::from_size_align(size, ALIGN).expect("large object layout");
        if self.bytes.load(Ordering::Relaxed).saturating_add(size) > self.limit {
            return Err(AllocError::OutOfMemory(layout));
        }
        let page = Arc::new(LargePage::allocate(size, marking)?);
        let mapped = page.mapping.size();
        let mut pages = self.pages.lock().unwrap();
        if self.bytes.load(Ordering::Relaxed).saturating_add(mapped) > self.limit {
            return Err(AllocError::OutOfMemory(layout));
        }
        let index = pages.partition_point(|other| other.object_base() < page.object_base());
        pages.insert(index, Arc::clone(&page));
        self.bytes.fetch_add(mapped, Ordering::Relaxed);
        self.live.fetch_add(size, Ordering::Relaxed);
        Ok(page)
    }

    pub fn find(&self, addr: usize) -> Option<Arc<LargePage>> {
        let pages = self.pages.lock().unwrap();
        let index = pages.partition_point(|page| page.object_base() <= addr);
        let page = pages.get(index.checked_sub(1)?)?;
        let base = page.object_base();
        (addr >= base && addr < base + page.object_size).then(|| Arc::clone(page))
    }

    pub fn clear_marks(&self) {
        for page in self.pages.lock().unwrap().iter() {
            page.flags()
                .fetch_and(!PAGE_LARGE_MARKED, Ordering::Release);
        }
    }

    pub fn set_marking(&self, enabled: bool) {
        let bits = PAGE_MARKING | PAGE_TO_INTERESTING;
        for page in self.pages.lock().unwrap().iter() {
            if enabled {
                page.flags().fetch_or(bits, Ordering::Release);
            } else {
                page.flags().fetch_and(!bits, Ordering::Release);
            }
        }
    }

    pub fn remembered_slots(&self) -> Vec<CellRef> {
        let mut slots = Vec::new();
        for page in self.pages.lock().unwrap().iter() {
            if page.flags().load(Ordering::Acquire) & PAGE_HAS_REMEMBERED != 0 {
                slots.extend(
                    page.remembered
                        .iter_set()
                        .map(|addr| unsafe { CellRef::from_addr(addr) }),
                );
            }
        }
        slots
    }

    pub fn clear_remembered(&self) {
        for page in self.pages.lock().unwrap().iter() {
            if page.flags().load(Ordering::Acquire) & PAGE_HAS_REMEMBERED != 0 {
                page.remembered.clear_all();
                page.flags()
                    .fetch_and(!PAGE_HAS_REMEMBERED, Ordering::Release);
            }
        }
    }

    /// Free unmarked pages and clear survivor marks under stop-the-world.
    pub fn sweep(&self) -> usize {
        let mut pages = self.pages.lock().unwrap();
        let (mut bytes, mut live) = (0, 0);
        pages.retain(|page| {
            let flags = page.flags();
            if flags.load(Ordering::Acquire) & PAGE_LARGE_MARKED != 0 {
                flags.fetch_and(!PAGE_LARGE_MARKED, Ordering::Release);
                live += page.object_size;
                bytes += page.mapping.size();
                true
            } else {
                false
            }
        });
        self.bytes.store(bytes, Ordering::Relaxed);
        self.live.store(live, Ordering::Relaxed);
        live
    }

    pub fn live_bytes(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> HeapStats {
        let capacity = self.bytes.load(Ordering::Relaxed);
        let used = self.live.load(Ordering::Relaxed);
        HeapStats {
            used,
            capacity,
            free: capacity.saturating_sub(used),
        }
    }
}
