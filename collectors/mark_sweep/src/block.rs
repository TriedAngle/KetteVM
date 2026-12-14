use crate::chunk::ChunkHeader;
use core::alloc::Layout;
use heap_api::{GcHost, HeapPtr, ObjectAddr};

pub const ALIGN: usize = 16;

pub fn need_for(layout: Layout) -> usize {
    debug_assert!(layout.size() > 0 && layout.align() <= ALIGN);
    layout.size().next_multiple_of(ALIGN)
}

#[derive(Clone, Copy)]
#[repr(C)]
struct FreeHeader {
    size: usize,
    next: Option<HeapPtr<FreeHeader>>,
}

pub struct FreeList {
    head: Option<HeapPtr<FreeHeader>>,
    pub free_bytes: usize,
    pub live_bytes: usize,
}

impl FreeList {
    pub fn from_promotion(base: HeapPtr<u8>, size: usize, live_bytes: usize) -> Self {
        let head = base.cast::<FreeHeader>();
        // Safety: `base` starts a free run of `size` bytes inside the chunk.
        unsafe { head.write(FreeHeader { size, next: None }) };
        Self {
            head: Some(head),
            free_bytes: size,
            live_bytes,
        }
    }

    pub fn covering(base: HeapPtr<u8>, size: usize) -> Self {
        Self::from_promotion(base, size, 0)
    }

    pub fn full(live_bytes: usize) -> Self {
        Self {
            head: None,
            free_bytes: 0,
            live_bytes,
        }
    }

    /// First-fit allocation.
    pub fn allocate(&mut self, layout: Layout) -> Option<HeapPtr<u8>> {
        let need = need_for(layout);
        let mut prev: Option<HeapPtr<FreeHeader>> = None;
        let mut run = self.head?;
        loop {
            // Safety: free runs stay mapped for the chunk's lifetime.
            let header = unsafe { run.read() };
            if header.size >= need {
                let remainder = header.size - need;
                let (next_link, given) = if remainder >= 2 * ALIGN {
                    let rest = unsafe { HeapPtr::from_addr(run.addr() + need) };
                    unsafe {
                        rest.write(FreeHeader {
                            size: remainder,
                            next: header.next,
                        })
                    };
                    (Some(rest), need)
                } else {
                    (header.next, header.size)
                };
                match prev {
                    Some(mut p) => unsafe { p.as_mut() }.next = next_link,
                    None => self.head = next_link,
                }
                self.free_bytes -= given;
                self.live_bytes += given;
                return Some(run.cast());
            }
            prev = Some(run);
            run = header.next?;
        }
    }

    /// Rebuilds the free list from the chunk's mark bits.
    pub fn sweep(&mut self, header: &ChunkHeader, usable: usize, host: &GcHost) {
        let start = header.object_base();
        let end = start + usable;
        self.head = None;
        self.free_bytes = 0;
        let mut live = 0usize;
        let mut tail: Option<HeapPtr<FreeHeader>> = None;
        let mut gap_start = start;
        for addr in header.mark_iter(usable) {
            let object = unsafe { ObjectAddr::from_addr(addr) };
            let object_size = (host.layout_of)(object).size().next_multiple_of(ALIGN);
            let gap = addr - gap_start;
            if gap >= 2 * ALIGN {
                self.push_free(&mut tail, gap_start, gap);
            } else {
                live += gap;
            }
            live += object_size;
            gap_start = addr + object_size;
        }
        let gap = end - gap_start;
        if gap >= 2 * ALIGN {
            self.push_free(&mut tail, gap_start, gap);
        } else {
            live += gap;
        }
        self.live_bytes = live;
    }

    fn push_free(&mut self, tail: &mut Option<HeapPtr<FreeHeader>>, addr: usize, size: usize) {
        let header = unsafe { HeapPtr::from_addr(addr) };
        unsafe { header.write(FreeHeader { size, next: None }) };
        match *tail {
            Some(mut t) => unsafe { t.as_mut() }.next = Some(header),
            None => self.head = Some(header),
        }
        *tail = Some(header);
        self.free_bytes += size;
    }
}
