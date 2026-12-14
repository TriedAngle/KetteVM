use super::{MapError, Protection};
use core::ffi::c_void;
use core::ptr::NonNull;

pub fn page_size() -> usize {
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

pub fn reserve(size: usize) -> Result<NonNull<u8>, MapError> {
    let pointer = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON | map_noreserve(),
            -1,
            0,
        )
    };
    if pointer == libc::MAP_FAILED {
        return Err(MapError::OutOfMemory { size });
    }
    // Safety: mmap returned a live mapping of `size` bytes.
    Ok(unsafe { NonNull::new_unchecked(pointer.cast::<u8>()) })
}

pub fn reserve_aligned(size: usize, align: usize) -> Result<NonNull<u8>, MapError> {
    if align <= page_size() {
        return reserve(size);
    }
    let total = size.checked_add(align).ok_or(MapError::InvalidSize)?;
    let raw = reserve(total)?;
    let raw_addr = raw.as_ptr() as usize;
    let aligned_addr = raw_addr.next_multiple_of(align);
    let leading = aligned_addr - raw_addr;
    let trailing = (raw_addr + total) - (aligned_addr + size);
    if leading > 0 {
        unmap(raw, leading);
    }
    if trailing > 0 {
        // Safety: trailing range lies inside the mapping just created.
        unmap(
            unsafe { NonNull::new_unchecked((aligned_addr + size) as *mut u8) },
            trailing,
        );
    }
    // Safety: aligned_addr..aligned_addr+size remains mapped.
    Ok(unsafe { NonNull::new_unchecked(aligned_addr as *mut u8) })
}

pub fn unmap(start: NonNull<u8>, len: usize) {
    unsafe {
        libc::munmap(start.as_ptr().cast::<c_void>(), len);
    }
}

pub fn protect(start: NonNull<u8>, len: usize, protection: Protection) -> Result<(), MapError> {
    let protection = match protection {
        Protection::None => libc::PROT_NONE,
        Protection::Read => libc::PROT_READ,
        Protection::ReadWrite => libc::PROT_READ | libc::PROT_WRITE,
        Protection::ReadExecute => libc::PROT_READ | libc::PROT_EXEC,
    };
    let status = unsafe { libc::mprotect(start.as_ptr().cast::<c_void>(), len, protection) };
    if status != 0 {
        return Err(MapError::Protection);
    }
    Ok(())
}

pub fn decommit(start: NonNull<u8>, len: usize) -> Result<(), MapError> {
    let status =
        unsafe { libc::madvise(start.as_ptr().cast::<c_void>(), len, libc::MADV_DONTNEED) };
    if status != 0 {
        return Err(MapError::Protection);
    }
    Ok(())
}

pub fn commit(_start: NonNull<u8>, _len: usize) -> Result<(), MapError> {
    Ok(())
}

pub fn flush_instruction_cache(start: NonNull<u8>, len: usize) {
    unsafe { flush_icache(start.as_ptr(), len) };
}

#[cfg(target_os = "macos")]
unsafe fn flush_icache(pointer: *mut u8, len: usize) {
    unsafe extern "C" {
        fn sys_icache_invalidate(start: *mut c_void, len: usize);
    }
    unsafe { sys_icache_invalidate(pointer.cast::<c_void>(), len) }
}

#[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
unsafe fn flush_icache(pointer: *mut u8, len: usize) {
    const LINE: usize = 64;
    let start = (pointer as usize) & !(LINE - 1);
    let end = pointer as usize + len;
    let mut address = start;
    while address < end {
        unsafe { core::arch::asm!("dc cvau, {address}", address = in(reg) address) };
        address += LINE;
    }
    unsafe { core::arch::asm!("dsb ish") };
    address = start;
    while address < end {
        unsafe { core::arch::asm!("ic ivau, {address}", address = in(reg) address) };
        address += LINE;
    }
    unsafe { core::arch::asm!("dsb ish", "isb") };
}

#[cfg(not(any(target_os = "macos", target_arch = "aarch64")))]
unsafe fn flush_icache(_pointer: *mut u8, _len: usize) {}

#[cfg(target_os = "linux")]
fn map_noreserve() -> libc::c_int {
    libc::MAP_NORESERVE
}

#[cfg(not(target_os = "linux"))]
fn map_noreserve() -> libc::c_int {
    0
}
