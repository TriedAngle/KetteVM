use super::{MapError, Protection};
use core::ffi::c_void;
use core::ptr::NonNull;

const MEM_COMMIT: u32 = 0x0000_1000;
const MEM_RESERVE: u32 = 0x0000_2000;
const MEM_DECOMMIT: u32 = 0x0000_4000;
const MEM_RELEASE: u32 = 0x0000_8000;

const PAGE_NOACCESS: u32 = 0x01;
const PAGE_READONLY: u32 = 0x02;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_EXECUTE_READ: u32 = 0x20;

#[repr(C)]
struct SystemInfo {
    processor_architecture: u16,
    reserved: u16,
    page_size: u32,
    minimum_application_address: *mut c_void,
    maximum_application_address: *mut c_void,
    active_processor_mask: usize,
    number_of_processors: u32,
    processor_type: u32,
    allocation_granularity: u32,
    processor_level: u16,
    processor_revision: u16,
}

unsafe extern "system" {
    fn VirtualAlloc(
        address: *mut c_void,
        size: usize,
        allocation_type: u32,
        protection: u32,
    ) -> *mut c_void;
    fn VirtualFree(address: *mut c_void, size: usize, free_type: u32) -> i32;
    fn VirtualProtect(
        address: *mut c_void,
        size: usize,
        new_protection: u32,
        old_protection: *mut u32,
    ) -> i32;
    fn GetSystemInfo(info: *mut SystemInfo);
    fn GetCurrentProcess() -> *mut c_void;
    fn FlushInstructionCache(process: *mut c_void, address: *const c_void, size: usize) -> i32;
}

pub fn page_size() -> usize {
    let mut info = SystemInfo {
        processor_architecture: 0,
        reserved: 0,
        page_size: 0,
        minimum_application_address: core::ptr::null_mut(),
        maximum_application_address: core::ptr::null_mut(),
        active_processor_mask: 0,
        number_of_processors: 0,
        processor_type: 0,
        allocation_granularity: 0,
        processor_level: 0,
        processor_revision: 0,
    };
    unsafe { GetSystemInfo(&mut info) };
    info.page_size as usize
}

pub fn reserve(size: usize) -> Result<NonNull<u8>, MapError> {
    let pointer = unsafe { VirtualAlloc(core::ptr::null_mut(), size, MEM_RESERVE, PAGE_NOACCESS) };
    NonNull::new(pointer.cast::<u8>()).ok_or(MapError::OutOfMemory { size })
}

pub fn reserve_aligned(size: usize, align: usize) -> Result<NonNull<u8>, MapError> {
    if align <= page_size() {
        return reserve(size);
    }
    let total = size.checked_add(align).ok_or(MapError::InvalidSize)?;
    for _ in 0..16 {
        let probe = reserve(total)?;
        let aligned = (probe.as_ptr() as usize).next_multiple_of(align);
        unmap(probe, total);
        let ptr = unsafe { VirtualAlloc(aligned as *mut c_void, size, MEM_RESERVE, PAGE_NOACCESS) };
        if let Some(nn) = NonNull::new(ptr.cast::<u8>()) {
            return Ok(nn);
        }
    }
    Err(MapError::OutOfMemory { size })
}

pub fn unmap(start: NonNull<u8>, _len: usize) {
    unsafe {
        VirtualFree(start.as_ptr().cast::<c_void>(), 0, MEM_RELEASE);
    }
}

pub fn protect(start: NonNull<u8>, len: usize, protection: Protection) -> Result<(), MapError> {
    let protection = match protection {
        Protection::None => PAGE_NOACCESS,
        Protection::Read => PAGE_READONLY,
        Protection::ReadWrite => PAGE_READWRITE,
        Protection::ReadExecute => PAGE_EXECUTE_READ,
    };
    let mut old = 0;
    let status =
        unsafe { VirtualProtect(start.as_ptr().cast::<c_void>(), len, protection, &mut old) };
    if status == 0 {
        return Err(MapError::Protection);
    }
    Ok(())
}

pub fn decommit(start: NonNull<u8>, len: usize) -> Result<(), MapError> {
    let status = unsafe { VirtualFree(start.as_ptr().cast::<c_void>(), len, MEM_DECOMMIT) };
    if status == 0 {
        return Err(MapError::Protection);
    }
    Ok(())
}

pub fn commit(start: NonNull<u8>, len: usize) -> Result<(), MapError> {
    let pointer = unsafe {
        VirtualAlloc(
            start.as_ptr().cast::<c_void>(),
            len,
            MEM_COMMIT,
            PAGE_READWRITE,
        )
    };
    if pointer.is_null() {
        return Err(MapError::OutOfMemory { size: len });
    }
    Ok(())
}

pub fn flush_instruction_cache(start: NonNull<u8>, len: usize) {
    unsafe {
        FlushInstructionCache(GetCurrentProcess(), start.as_ptr().cast::<c_void>(), len);
    }
}
