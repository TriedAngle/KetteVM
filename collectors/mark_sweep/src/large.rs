use crate::block::ALIGN;
use core::alloc::Layout;
use heap_api::{AllocError, CellRef, HeapPtr, HeapStats, ObjectAddr};
use heap_utils::{Bitmap, MMapBuffer};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Objects above this size get a dedicated page instead of a chunk.
pub const LARGE_OBJECT_THRESHOLD: usize = 128 * 1024;

/// One large object in its own mapping. The mapping may be larger than the
/// object because mmap rounds to the OS page size.
pub struct LargePage {
    mapping: MMapBuffer,
    object_size: usize,
    marked: AtomicBool,
    remembered: Bitmap,
}

impl LargePage {
    fn allocate(size: usize) -> Result<Self, AllocError> {
        let mapping = MMapBuffer::new(size)?;
        // Commit the object pages now; the heap's reservation stays lazy.
        let object = mapping.region(0, size);
        let base = object.addr();
        let remembered = Bitmap::new(base, size, 8);
        Ok(Self {
            mapping,
            object_size: size,
            marked: AtomicBool::new(false),
            remembered,
        })
    }

    #[inline(always)]
    pub fn object_base(&self) -> usize {
        self.mapping.start().addr()
    }

    #[inline(always)]
    pub fn object_base_ptr(&self) -> HeapPtr<u8> {
        self.mapping.start()
    }

    #[inline(always)]
    pub fn object(&self) -> ObjectAddr {
        unsafe { ObjectAddr::from_addr(self.object_base()) }
    }

    #[inline(always)]
    pub fn object_size(&self) -> usize {
        self.object_size
    }

    #[inline(always)]
    pub fn mapping_size(&self) -> usize {
        self.mapping.size()
    }

    #[inline(always)]
    pub fn contains(&self, addr: usize) -> bool {
        let base = self.object_base();
        addr >= base && addr < base + self.object_size
    }

    /// Marks the page's single object; `true` when this call claimed it.
    #[inline(always)]
    pub fn try_mark(&self) -> bool {
        !self.marked.swap(true, Ordering::AcqRel)
    }

    #[inline(always)]
    pub fn is_marked(&self) -> bool {
        self.marked.load(Ordering::Acquire)
    }

    #[inline(always)]
    pub fn clear_mark(&self) {
        self.marked.store(false, Ordering::Release);
    }

    #[inline(always)]
    pub fn remember(&self, slot_addr: usize) {
        debug_assert!(
            self.contains(slot_addr) && slot_addr & 0b111 == 0,
            "unaligned large-page remembered slot"
        );
        self.remembered.set(slot_addr);
    }

    pub fn remembered_slots(&self) -> impl Iterator<Item = usize> + '_ {
        self.remembered.iter_set()
    }

    #[inline(always)]
    pub fn clear_remembered(&self) {
        self.remembered.clear_all();
    }
}

/// The set of live large pages, sorted by object address.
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

    pub fn allocate(&self, size: usize) -> Result<Arc<LargePage>, AllocError> {
        let layout = Layout::from_size_align(size, ALIGN).expect("large object layout");
        if self.bytes.load(Ordering::Relaxed).saturating_add(size) > self.limit {
            return Err(AllocError::OutOfMemory(layout));
        }
        let page = Arc::new(LargePage::allocate(size)?);
        let mapped = page.mapping_size();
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

    /// The page containing `addr`, if any.
    pub fn find(&self, addr: usize) -> Option<Arc<LargePage>> {
        let pages = self.pages.lock().unwrap();
        let index = pages.partition_point(|page| page.object_base() <= addr);
        let page = pages.get(index.checked_sub(1)?)?;
        page.contains(addr).then(|| Arc::clone(page))
    }

    pub fn contains(&self, addr: usize) -> bool {
        self.find(addr).is_some()
    }

    pub fn snapshot(&self) -> Arc<Vec<Arc<LargePage>>> {
        Arc::new(self.pages.lock().unwrap().clone())
    }

    pub fn clear_marks(&self) {
        for page in self.pages.lock().unwrap().iter() {
            page.clear_mark();
        }
    }

    pub fn remembered_slots(&self) -> Vec<CellRef> {
        let pages = self.pages.lock().unwrap();
        let mut slots = Vec::new();
        for page in pages.iter() {
            slots.extend(
                page.remembered_slots()
                    .map(|addr| unsafe { CellRef::from_addr(addr) }),
            );
        }
        slots
    }

    pub fn clear_remembered(&self) {
        for page in self.pages.lock().unwrap().iter() {
            page.clear_remembered();
        }
    }

    /// Free unmarked pages and clear the marks of survivors. Must run under
    /// stop-the-world, after marking and weak settlement. Dead pages are
    /// released immediately; there are no post-sweep pointer updates.
    pub fn sweep(&self) -> usize {
        let mut pages = self.pages.lock().unwrap();
        let mut bytes = 0;
        let mut live = 0;
        pages.retain(|page| {
            if page.is_marked() {
                page.clear_mark();
                live += page.object_size();
                bytes += page.mapping_size();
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
