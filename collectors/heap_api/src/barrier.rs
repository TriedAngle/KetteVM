use crate::{RawCell, TAG_MASK, Word};
use core::sync::atomic::{AtomicU64, Ordering};

/// Alignment and size of a chunked collector page.
pub const BARRIER_CHUNK_SIZE: usize = 256 * 1024;
pub const BARRIER_CHUNK_MASK: usize = !(BARRIER_CHUNK_SIZE - 1);
pub const BARRIER_HEADER_SIZE: usize = 8 * 1024;
/// Byte offset of `remembered: [AtomicU64; 512]` inside `ChunkHeader`.
pub const BARRIER_REMEMBERED_OFFSET: usize = 8;

/// Page flags at offset 0 of every chunk and large-page header.
///
/// The inline fast path checks only bits 0 and 1:
/// - Marking off:
///   - young chunk: `PAGE_YOUNG | PAGE_TO_INTERESTING`
///   - old chunk:   `PAGE_FROM_INTERESTING`
///   - large page:  `PAGE_LARGE | PAGE_FROM_INTERESTING`
/// - Marking on (concurrent marking):
///   - all pages also set `PAGE_MARKING | PAGE_FROM_INTERESTING | PAGE_TO_INTERESTING`
pub const PAGE_FROM_INTERESTING: u64 = 1 << 0;
pub const PAGE_TO_INTERESTING: u64 = 1 << 1;
pub const PAGE_YOUNG: u64 = 1 << 2;
pub const PAGE_LARGE: u64 = 1 << 3;
pub const PAGE_MARKING: u64 = 1 << 4;
pub const PAGE_HAS_REMEMBERED: u64 = 1 << 5;
pub const PAGE_EVACUATION_CANDIDATE: u64 = 1 << 6;
pub const PAGE_LARGE_MARKED: u64 = 1 << 7;

static DISABLED_FLAGS: AtomicU64 = AtomicU64::new(0);

/// Concrete per-thread fast-path write-barrier descriptor owned by `Heap`
/// (analogous to [`crate::Tlab`]).
#[derive(Debug, Clone, Copy)]
pub struct WriteBarrier {
    mask: usize,
    fallback: usize,
}

impl WriteBarrier {
    pub fn disabled() -> Self {
        Self {
            mask: 0,
            fallback: &DISABLED_FLAGS as *const AtomicU64 as usize,
        }
    }

    pub const fn chunked() -> Self {
        Self {
            mask: BARRIER_CHUNK_MASK,
            fallback: 0,
        }
    }

    #[inline(always)]
    fn header_addr(self, word: Word) -> usize {
        ((word as usize) & self.mask) | self.fallback
    }

    /// Inline fast path. Returns `true` when handled inline, or `false` when
    /// `LocalHeap::write_barrier` must run.
    #[inline(always)]
    pub fn try_record(self, host: Word, slot: &RawCell, value: Word) -> bool {
        let host_hdr = self.header_addr(host);
        // Safety: for `chunked()`, every heap object lives on a `BARRIER_CHUNK_SIZE`-aligned
        // chunk or large page whose offset 0 is `flags: AtomicU64`; for `disabled()`,
        // `header_addr` returns `&DISABLED_FLAGS`.
        let hflags = unsafe { (*(host_hdr as *const AtomicU64)).load(Ordering::Relaxed) };
        if hflags & PAGE_FROM_INTERESTING == 0 {
            return true;
        }
        let val_hdr = self.header_addr(value);
        let vflags = unsafe { (*(val_hdr as *const AtomicU64)).load(Ordering::Relaxed) };
        if vflags & PAGE_TO_INTERESTING == 0 {
            return true;
        }
        if (hflags & PAGE_LARGE) != 0
            || ((hflags & PAGE_MARKING) != 0 && (vflags & PAGE_YOUNG) == 0)
        {
            return false;
        }
        let slot_addr = slot as *const RawCell as usize;
        debug_assert_eq!(
            self.header_addr(slot_addr as Word),
            host_hdr,
            "write_barrier host chunk does not match slot chunk"
        );
        debug_assert!(
            slot_addr >= (host & !TAG_MASK) as usize,
            "write_barrier slot precedes host object"
        );
        let offset = slot_addr - host_hdr - BARRIER_HEADER_SIZE;
        debug_assert!(
            slot_addr >= host_hdr + BARRIER_HEADER_SIZE
                && offset < BARRIER_CHUNK_SIZE - BARRIER_HEADER_SIZE
                && (slot_addr & 0b111) == 0,
            "unaligned or out-of-range remembered slot"
        );
        let bit = offset >> 3;
        let word_idx = bit >> 6;
        let mask = 1u64 << (bit & 63);
        let words = (host_hdr + BARRIER_REMEMBERED_OFFSET) as *const AtomicU64;
        // Safety: `ChunkHeader::remembered` sits at `BARRIER_REMEMBERED_OFFSET`
        // with 512 `AtomicU64` words covering all 8-byte slots in the chunk.
        let word = unsafe { &*words.add(word_idx) };
        if word.load(Ordering::Relaxed) & mask == 0 {
            word.fetch_or(mask, Ordering::Release);
            if hflags & PAGE_HAS_REMEMBERED == 0 {
                // Safety: `host_hdr` is the live `flags: AtomicU64` at offset 0.
                unsafe {
                    (*(host_hdr as *const AtomicU64))
                        .fetch_or(PAGE_HAS_REMEMBERED, Ordering::Release);
                }
            }
        }
        true
    }
}
