use crate::HeapPtr;
use core::cell::Cell;

/// A thread-local allocation window: memory the owning thread bumps into
/// objects without touching the collector.
///
/// The VM owns the window; collectors only hand out fresh ones through
/// `LocalHeap::allocate_slow`. Every
/// window starts [`Tlab::ALIGN`]-aligned and is consumed in multiples of
/// that alignment, so `try_alloc` never needs to realign the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlabKind {
    Young,
    Old,
    Large,
}

#[derive(Debug)]
pub struct Tlab {
    cursor: Cell<Option<HeapPtr<u8>>>,
    end: usize,
    kind: TlabKind,
}

impl Tlab {
    /// The allocation alignment guaranteed by the heap: every object starts
    /// at a multiple of this. Larger object alignments are unsupported.
    pub const ALIGN: usize = 16;

    pub const fn empty() -> Self {
        Self {
            cursor: Cell::new(None),
            end: 0,
            kind: TlabKind::Young,
        }
    }

    /// A window covering `[start, start + len)`. `start` must be
    /// `ALIGN`-aligned and `len` a multiple of it.
    pub fn new(start: HeapPtr<u8>, len: usize) -> Self {
        Self::with_kind(start, len, TlabKind::Young)
    }

    pub fn with_kind(start: HeapPtr<u8>, len: usize, kind: TlabKind) -> Self {
        debug_assert_eq!(start.addr() % Self::ALIGN, 0);
        debug_assert_eq!(len % Self::ALIGN, 0);
        Self {
            cursor: Cell::new(Some(start)),
            end: start.addr() + len,
            kind,
        }
    }

    #[inline(always)]
    pub fn kind(&self) -> TlabKind {
        self.kind
    }

    /// Bytes left before the next window refill.
    #[inline(always)]
    pub fn remaining(&self) -> usize {
        self.cursor
            .get()
            .map_or(0, |cursor| self.end - cursor.addr())
    }

    /// Reserve `size` bytes (a multiple of `ALIGN`) from the window, or
    /// `None` when it does not fit. Never touches the collector.
    #[inline(always)]
    pub fn try_alloc(&self, size: usize) -> Option<HeapPtr<u8>> {
        let cursor = self.cursor.get()?;
        let next = cursor.addr().checked_add(size)?;
        if next > self.end {
            return None;
        }
        // Safety: the window is one collector allocation; `next` is in it.
        self.cursor.set(Some(unsafe { cursor.offset(size) }));
        Some(cursor)
    }

    /// Drop the window: after a park or collection the collector may
    /// reclaim the span, so the owner must treat it as gone.
    pub fn invalidate(&mut self) {
        self.cursor.set(None);
        self.end = 0;
        self.kind = TlabKind::Young;
    }
}
