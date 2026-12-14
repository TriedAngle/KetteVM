use core::alloc::Layout;
use heap_api::{AllocError, HeapPtr};
use syscalls::{Mapping, page_size};

/// Lazily-committed anonymous memory mapping. Pages are provided by the OS
/// on first touch; nothing is committed up front.
pub struct MMapBuffer {
    mapping: Mapping,
}

impl MMapBuffer {
    pub fn new(size: usize) -> Result<Self, AllocError> {
        let mapping = Mapping::reserve(size).map_err(|_| {
            AllocError::OutOfMemory(
                Layout::from_size_align(size, page_size()).expect("mapping layout"),
            )
        })?;
        Ok(Self { mapping })
    }

    pub fn new_aligned(size: usize, align: usize) -> Result<Self, AllocError> {
        let mapping = Mapping::reserve_aligned(size, align).map_err(|_| {
            AllocError::OutOfMemory(Layout::from_size_align(size, align).expect("mapping layout"))
        })?;
        Ok(Self { mapping })
    }

    pub fn start(&self) -> HeapPtr<u8> {
        // Safety: the mapping owns a live page-aligned allocation.
        unsafe { HeapPtr::from_non_null(self.mapping.start()) }
    }

    pub fn size(&self) -> usize {
        self.mapping.len()
    }

    pub fn contains(&self, addr: usize) -> bool {
        self.mapping.contains(addr)
    }

    /// The `len` bytes at `offset`, as a pointer into the mapping.
    pub fn region(&self, offset: usize, len: usize) -> HeapPtr<u8> {
        debug_assert!(
            offset
                .checked_add(len)
                .is_some_and(|end| end <= self.size()),
            "region outside the mapping"
        );
        if len > 0 {
            self.mapping
                .commit(offset, len)
                .expect("failed to commit mapping region");
        }
        // Safety: the mapping covers `offset..offset + len` and never moves.
        unsafe { HeapPtr::from_non_null(self.mapping.pointer_at(offset)) }
    }

    pub fn decommit(&self, addr: HeapPtr<u8>, len: usize) {
        debug_assert!(self.contains(addr.addr()));
        let base = self.mapping.start().as_ptr() as usize;
        let offset = addr.addr() - base;
        let _ = self.mapping.decommit(offset, len);
    }
}
