use super::{MapError, Protection};
use core::ptr::NonNull;

pub fn page_size() -> usize {
    4096
}

pub fn reserve(_size: usize) -> Result<NonNull<u8>, MapError> {
    Err(MapError::OutOfMemory { size: _size })
}

pub fn reserve_aligned(_size: usize, _align: usize) -> Result<NonNull<u8>, MapError> {
    Err(MapError::OutOfMemory { size: _size })
}

pub fn unmap(_start: NonNull<u8>, _len: usize) {}

pub fn protect(_start: NonNull<u8>, _len: usize, _protection: Protection) -> Result<(), MapError> {
    Err(MapError::Protection)
}

pub fn decommit(_start: NonNull<u8>, _len: usize) -> Result<(), MapError> {
    Err(MapError::Protection)
}

pub fn commit(_start: NonNull<u8>, _len: usize) -> Result<(), MapError> {
    Err(MapError::Protection)
}

pub fn flush_instruction_cache(_start: NonNull<u8>, _len: usize) {}
