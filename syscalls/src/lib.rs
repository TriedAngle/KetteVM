use core::ptr::NonNull;

#[cfg(not(any(unix, windows)))]
mod fallback;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(not(any(unix, windows)))]
use fallback as imp;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
use windows as imp;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protection {
    None,
    Read,
    ReadWrite,
    ReadExecute,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapError {
    InvalidSize,
    OutOfMemory { size: usize },
    Protection,
}

impl core::fmt::Display for MapError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidSize => f.write_str("invalid mapping size"),
            Self::OutOfMemory { size } => write!(f, "out of memory mapping {size} bytes"),
            Self::Protection => f.write_str("failed to change mapping protection"),
        }
    }
}

impl std::error::Error for MapError {}

/// A page-rounded anonymous mapping.
pub struct Mapping {
    start: NonNull<u8>,
    len: usize,
}

impl Mapping {
    /// Reserve `size` bytes of anonymous address space. On Unix the mapping
    /// is immediately read/write and lazily backed by the OS; on Windows it
    /// is reserved but uncommitted until [`Self::commit`].
    pub fn reserve(size: usize) -> Result<Self, MapError> {
        if size == 0 {
            return Err(MapError::InvalidSize);
        }
        let page = page_size();
        if page == 0 {
            return Err(MapError::InvalidSize);
        }
        let len = size
            .checked_next_multiple_of(page)
            .ok_or(MapError::InvalidSize)?;
        let start = imp::reserve(len)?;
        Ok(Self { start, len })
    }

    /// Map `size` bytes as private read/write anonymous memory. The mapping
    /// is page-rounded and, on Unix, lazily committed by the OS.
    pub fn new(size: usize) -> Result<Self, MapError> {
        let mapping = Self::reserve(size)?;
        mapping.commit(0, mapping.len())?;
        Ok(mapping)
    }

    #[inline(always)]
    pub fn start(&self) -> NonNull<u8> {
        self.start
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn contains(&self, addr: usize) -> bool {
        let base = self.start.as_ptr() as usize;
        (base..base + self.len).contains(&addr)
    }

    /// A pointer to `offset` inside the mapping.
    pub fn pointer_at(&self, offset: usize) -> NonNull<u8> {
        assert!(offset <= self.len, "mapping offset out of range");
        unsafe { NonNull::new_unchecked(self.start.as_ptr().add(offset)) }
    }

    /// Change protection for the page-rounded range starting at `offset`.
    pub fn protect(
        &self,
        offset: usize,
        len: usize,
        protection: Protection,
    ) -> Result<(), MapError> {
        let (start, len) = self.range(offset, len)?;
        imp::protect(
            unsafe { NonNull::new_unchecked(self.start.as_ptr().add(start)) },
            len,
            protection,
        )
    }

    /// Drop physical pages while keeping the address range usable.
    pub fn decommit(&self, offset: usize, len: usize) -> Result<(), MapError> {
        let (start, len) = self.range(offset, len)?;
        imp::decommit(
            unsafe { NonNull::new_unchecked(self.start.as_ptr().add(start)) },
            len,
        )
    }

    /// Recommit a previously decommitted range. A no-op on Unix.
    pub fn commit(&self, offset: usize, len: usize) -> Result<(), MapError> {
        let (start, len) = self.range(offset, len)?;
        imp::commit(
            unsafe { NonNull::new_unchecked(self.start.as_ptr().add(start)) },
            len,
        )
    }

    /// Flush the instruction cache for the range after writing code.
    pub fn flush_instruction_cache(&self, offset: usize, len: usize) {
        if len == 0 {
            return;
        }
        assert!(
            offset.checked_add(len).is_some_and(|end| end <= self.len),
            "instruction cache range out of bounds"
        );
        imp::flush_instruction_cache(
            unsafe { NonNull::new_unchecked(self.start.as_ptr().add(offset)) },
            len,
        );
    }

    fn range(&self, offset: usize, len: usize) -> Result<(usize, usize), MapError> {
        if len == 0 || offset >= self.len {
            return Err(MapError::InvalidSize);
        }
        let page = page_size();
        if page == 0 {
            return Err(MapError::InvalidSize);
        }
        let start = offset - offset % page;
        let end = offset.checked_add(len).ok_or(MapError::InvalidSize)?;
        if end > self.len {
            return Err(MapError::InvalidSize);
        }
        let end = end
            .checked_next_multiple_of(page)
            .map(|end| end.min(self.len))
            .ok_or(MapError::InvalidSize)?;
        if start >= end {
            return Err(MapError::InvalidSize);
        }
        Ok((start, end - start))
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        imp::unmap(self.start, self.len);
    }
}

// Safety: an anonymous mapping is process-wide memory; the APIs take `&self`
// and perform only OS-level operations.
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

/// The OS page size.
pub fn page_size() -> usize {
    imp::page_size()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_rounds_to_pages_and_changes_protection() {
        let mapping = Mapping::new(1).unwrap();
        assert_eq!(mapping.len() % page_size(), 0);
        mapping
            .protect(0, mapping.len(), Protection::ReadWrite)
            .unwrap();
        mapping
            .protect(0, mapping.len(), Protection::ReadExecute)
            .unwrap();
        mapping.flush_instruction_cache(0, mapping.len());
        mapping
            .protect(0, mapping.len(), Protection::ReadWrite)
            .unwrap();
        mapping.decommit(0, mapping.len()).unwrap();
        mapping.commit(0, mapping.len()).unwrap();
    }

    #[test]
    fn invalid_ranges_are_rejected() {
        let mapping = Mapping::new(1).unwrap();
        assert!(matches!(
            mapping.protect(0, mapping.len() + 1, Protection::Read),
            Err(MapError::InvalidSize)
        ));
        assert!(matches!(
            mapping.decommit(mapping.len(), 1),
            Err(MapError::InvalidSize)
        ));
    }
}
