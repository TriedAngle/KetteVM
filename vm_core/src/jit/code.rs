use syscalls::{MapError, Mapping, Protection};

/// Executable code memory. Pages are written while writable and become
/// executable only after the whole batch has been copied.
pub struct CodeHeap {
    pages: Vec<CodePage>,
}

struct CodePage {
    mapping: Mapping,
    used: usize,
    executable: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CodeHeapStats {
    pub pages: usize,
    pub mapped: usize,
    pub used: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeHeapError {
    OutOfMemory,
    Protection,
    InvalidSize,
}

impl CodeHeap {
    pub fn new() -> Self {
        Self { pages: Vec::new() }
    }

    /// Reserve one page pack large enough for `size` bytes, rounded up to the
    /// OS page size. The batch is copied into this pack and sealed together.
    pub fn reserve(&mut self, size: usize) -> Result<usize, CodeHeapError> {
        let mapping = Mapping::new(size).map_err(map_error)?;
        self.pages.push(CodePage {
            mapping,
            used: 0,
            executable: false,
        });
        Ok(self.pages.len() - 1)
    }

    /// Copy `bytes` into a page pack at `align`, returning the byte offset.
    pub fn place(
        &mut self,
        page: usize,
        bytes: &[u8],
        align: usize,
    ) -> Result<usize, CodeHeapError> {
        let page = self.pages.get_mut(page).ok_or(CodeHeapError::InvalidSize)?;
        let align = align.max(1);
        let offset = page
            .used
            .checked_next_multiple_of(align)
            .ok_or(CodeHeapError::InvalidSize)?;
        let end = offset
            .checked_add(bytes.len())
            .ok_or(CodeHeapError::InvalidSize)?;
        if end > page.mapping.len() {
            return Err(CodeHeapError::InvalidSize);
        }
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                page.mapping.start().as_ptr().add(offset),
                bytes.len(),
            );
        }
        page.used = end;
        Ok(offset)
    }

    pub fn entry(&self, page: usize, offset: usize) -> *const u8 {
        let page = &self.pages[page];
        debug_assert!(offset <= page.mapping.len());
        unsafe { page.mapping.start().as_ptr().add(offset) }
    }

    /// Make the whole page pack executable. No code from this pack may be
    /// published before this succeeds.
    pub fn seal(&mut self, page: usize) -> Result<(), CodeHeapError> {
        let page = self.pages.get_mut(page).ok_or(CodeHeapError::InvalidSize)?;
        if page.executable {
            return Ok(());
        }
        page.mapping
            .protect(0, page.mapping.len(), Protection::ReadExecute)
            .map_err(map_error)?;
        page.mapping.flush_instruction_cache(0, page.mapping.len());
        page.executable = true;
        Ok(())
    }

    pub fn stats(&self) -> CodeHeapStats {
        let mut stats = CodeHeapStats::default();
        for page in &self.pages {
            stats.pages += 1;
            stats.mapped += page.mapping.len();
            stats.used += page.used;
        }
        stats
    }
}

fn map_error(error: MapError) -> CodeHeapError {
    match error {
        MapError::OutOfMemory { .. } => CodeHeapError::OutOfMemory,
        MapError::Protection => CodeHeapError::Protection,
        MapError::InvalidSize => CodeHeapError::InvalidSize,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_rounds_to_page_size_and_seals() {
        let mut heap = CodeHeap::new();
        let page = heap.reserve(4).unwrap();
        assert_eq!(heap.place(page, &[0xaa, 0xbb], 1).unwrap(), 0);
        assert_eq!(heap.place(page, &[0xcc], 16).unwrap(), 16);
        let stats = heap.stats();
        assert_eq!(stats.pages, 1);
        assert_eq!(stats.used, 17);
        assert_eq!(stats.mapped % syscalls::page_size(), 0);
        heap.seal(page).unwrap();
        assert_eq!(heap.stats().used, 17);
    }

    #[test]
    fn place_rejects_a_batch_larger_than_its_page() {
        let mut heap = CodeHeap::new();
        let page = heap.reserve(1).unwrap();
        let oversized = vec![0; syscalls::page_size() + 1];
        assert_eq!(
            heap.place(page, &oversized, 16),
            Err(CodeHeapError::InvalidSize)
        );
    }
}
