//! User-space memory access for the syscall layer.
//!
//! Every syscall that dereferences a user pointer goes through this module so
//! that the three things which must not be got wrong live in exactly one place:
//!
//! * **Range validation.** A user-supplied `ptr + len` may wrap around the
//!   address space. That is not a "return `EFAULT`" path inside `axmm`: its
//!   `AddrSpace::contains_range` builds a `VirtAddrRange` with
//!   `AddrRange::from_start_size`, which **panics** when `start + size`
//!   overflows. A user task could therefore take the whole machine down with
//!   `write(fd, usize::MAX - 8, 16)`. Everything that comes from user space is
//!   checked here first, so `axmm` only ever sees a well-formed range.
//! * **Length limits.** `count`/`len` come straight from user registers.
//!   Without a cap, `read(fd, buf, 1 << 40)` would try to allocate a terabyte
//!   in the kernel before it ever looks at the (unmapped) user buffer. Linux
//!   caps a single transfer at `MAX_RW_COUNT`; we do the same.
//! * **Bounded string reads.** Paths are NUL-terminated strings of unknown
//!   length. Reading a fixed 4 KiB block requires the *whole* block to be
//!   mapped, which turns a perfectly valid short path at the end of a mapping
//!   into `EFAULT` -- and reads past the end of the string. `read_c_string`
//!   walks page by page so it stops exactly where user space ends.
//!
//! The distinction the callers must keep in mind: everything here takes the
//! target `AddrSpace` explicitly (usually `pcb.aspace.lock()`), because the
//! pointer is only meaningful together with the address space it belongs to.

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

use axerrno::{AxError, AxResult, LinuxError};
use axmm::AddrSpace;
use memory_addr::{PAGE_SIZE_4K, VirtAddr};

// ============================================================
// Limits
// ============================================================

/// One past the highest address a user task may map.
///
/// Mirrors [`crate::process::layout::user_space_top`]: both instruction sets
/// get the same 256 GiB window (`0x40_0000_0000`), which also keeps RISC-V's
/// Sv39 (38-bit) virtual addresses legal.
pub const USER_SPACE_END: usize = 0x40_0000_0000;

/// Linux's `MAX_RW_COUNT` is `INT_MAX & PAGE_MASK` (0x7fff_f000, ~2 GiB), but
/// Linux never *allocates* anything close to that: it copies through the user
/// page tables one page at a time. This kernel builds a kernel-side bounce
/// buffer first, so the cap has to be a size the machine can actually allocate
/// -- 8 MiB. A caller that asks for more is short-read/short-written, which
/// every libc handles by looping, instead of taking an allocation failure that
/// would surface as a panic.
pub const MAX_RW_COUNT: usize = 8 * 1024 * 1024;

/// Linux's `IOV_MAX`: the largest `iovcnt` accepted by `readv`/`writev`.
pub const IOV_MAX: usize = 1024;

/// `PATH_MAX`: the longest path name the kernel accepts.
pub const PATH_MAX: usize = 4096;

/// `socklen_t` sanity bound for the `sockaddr` copies in `crate::net`.
pub const MAX_SOCKADDR_LEN: usize = 128;

/// Clamp a user-supplied transfer length to what a single syscall may copy.
///
/// Linux truncates instead of failing, so `read(fd, buf, SIZE_MAX)` copies at
/// most `MAX_RW_COUNT` bytes and reports that as the result.
#[inline]
pub fn clamp_rw_count(count: usize) -> usize {
    count.min(MAX_RW_COUNT)
}

/// Reject a length that cannot even be rounded up to a page boundary without
/// overflowing the address space.
///
/// `memory_addr`'s `align_up_4k` is `(x + 4095) & !4095`, which panics on
/// overflow; `mmap`/`munmap`/`mprotect` take their length straight from a user
/// register, so they must call this before rounding.
#[inline]
pub fn check_len(len: usize) -> AxResult<()> {
    if len > USER_SPACE_END {
        return Err(AxError::InvalidInput);
    }
    Ok(())
}

/// Build the `AxError` that carries an exact Linux errno.
///
/// `AxErrorKind` does not have a variant for every errno (`ECHILD`, `EPERM`,
/// `ENAMETOOLONG`, ...), so the ones the syscall layer needs are constructed
/// explicitly instead of being approximated by a nearby `AxErrorKind`.
#[inline]
pub fn linux_errcode(e: LinuxError) -> AxError {
    AxError::from(e)
}

// ============================================================
// Validation
// ============================================================

/// Validate a `[ptr, ptr + len)` range coming from user space.
///
/// Returns `EFAULT` for a null pointer, an overflowing range or a range that
/// leaves the user window; `EINVAL` when the length exceeds [`MAX_RW_COUNT`]
/// (callers that follow Linux semantics clamp with [`clamp_rw_count`] first).
///
/// `len == 0` is always fine -- a zero-length transfer never dereferences the
/// pointer, and Linux accepts a null buffer for it.
pub fn check_user_range(ptr: usize, len: usize) -> AxResult<()> {
    if len == 0 {
        return Ok(());
    }
    if len > MAX_RW_COUNT {
        return Err(AxError::InvalidInput);
    }
    if ptr == 0 {
        return Err(AxError::BadAddress);
    }
    let end = ptr.checked_add(len).ok_or(AxError::BadAddress)?;
    if end > USER_SPACE_END {
        return Err(AxError::BadAddress);
    }
    Ok(())
}

// ============================================================
// Copies
// ============================================================

/// Copy `len` bytes out of user space into a fresh kernel buffer.
///
/// The buffer is allocated only *after* the range has been validated, so a
/// bogus length can no longer drive a huge allocation.
pub fn copy_from_user(aspace: &AddrSpace, ptr: usize, len: usize) -> AxResult<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    check_user_range(ptr, len)?;
    let mut buf = alloc::vec![0u8; len];
    aspace.read(VirtAddr::from_usize(ptr), &mut buf)?;
    Ok(buf)
}

/// Copy a kernel buffer into user space.
///
/// Takes `&mut AddrSpace` because writing through a copy-on-write page has to
/// install a private copy first (see `axmm::AddrSpace::write`).
pub fn copy_to_user(aspace: &mut AddrSpace, ptr: usize, data: &[u8]) -> AxResult<()> {
    if data.is_empty() {
        return Ok(());
    }
    check_user_range(ptr, data.len())?;
    aspace.write(VirtAddr::from_usize(ptr), data)?;
    Ok(())
}

/// Copy a little-endian `u32` into user space.
pub fn copy_to_user_u32(aspace: &mut AddrSpace, ptr: usize, val: u32) -> AxResult<()> {
    copy_to_user(aspace, ptr, &val.to_le_bytes())
}

/// Copy a little-endian `u64` into user space.
pub fn copy_to_user_u64(aspace: &mut AddrSpace, ptr: usize, val: u64) -> AxResult<()> {
    copy_to_user(aspace, ptr, &val.to_le_bytes())
}

// ============================================================
// Strings
// ============================================================

/// Read a NUL-terminated string from user space.
///
/// Walks one page at a time and stops at the first unmapped page *of the string
/// itself*, so a path that ends right before an unmapped page still works
/// (reading a fixed 4 KiB block would demand the whole block be mapped).
///
/// Errors:
/// * `EFAULT` -- `ptr` is null, or nothing at all could be read;
/// * `EINVAL` -- the bytes are not valid UTF-8 (every path this runner handles
///   is ASCII, so this only fires on genuinely corrupt input);
/// * `ENAMETOOLONG` -- no NUL within `max_len` bytes.
pub fn read_c_string(aspace: &AddrSpace, ptr: usize, max_len: usize) -> AxResult<String> {
    String::from_utf8(read_c_bytes(aspace, ptr, max_len)?).map_err(|_| AxError::InvalidInput)
}

pub fn read_c_bytes(aspace: &AddrSpace, ptr: usize, max_len: usize) -> AxResult<Vec<u8>> {
    if ptr == 0 {
        return Err(AxError::BadAddress);
    }
    let max_len = max_len.min(PATH_MAX);
    let mut out: Vec<u8> = Vec::with_capacity(64);
    let mut addr = ptr;

    while out.len() < max_len {
        // Do not even ask `axmm` about a range that cannot be described
        // (overflow) or that left user space: the mapping ends here.
        if check_user_range(addr, 1).is_err() {
            break;
        }
        let page_off = addr & (PAGE_SIZE_4K - 1);
        let chunk = (PAGE_SIZE_4K - page_off).min(max_len - out.len());
        let mut buf = alloc::vec![0u8; chunk];
        if aspace.read(VirtAddr::from_usize(addr), &mut buf).is_err() {
            // Unmapped page: the string is terminated by the end of the
            // mapping. Whether that is an error is decided below.
            break;
        }
        if let Some(pos) = buf.iter().position(|&b| b == 0) {
            out.extend_from_slice(&buf[..pos]);
            return Ok(out);
        }
        out.extend_from_slice(&buf);
        addr += chunk;
    }

    if out.is_empty() || out.len() < max_len {
        // Either unreadable from the start, or the mapping ended without a NUL.
        return Err(AxError::BadAddress);
    }
    Err(linux_errcode(LinuxError::ENAMETOOLONG))
}

/// Read a NUL-terminated string, treating any failure as the empty string.
///
/// Used by the "best effort" callers (`mount`, `umount2`) that historically
/// defaulted to `""` when the pointer was unusable.
pub fn read_c_string_or_empty(aspace: &AddrSpace, ptr: usize, max_len: usize) -> String {
    read_c_string(aspace, ptr, max_len).unwrap_or_default()
}

/// Read an array of NUL-terminated strings (`argv`/`envp`).
///
/// Stops at the first null pointer, at `limit` entries, or as soon as the
/// pointer array itself becomes unreadable -- the last case is not an error
/// because it is how a stack-allocated `argv` looks when the array is shorter
/// than `limit`.
pub fn read_c_string_array(
    aspace: &AddrSpace,
    ptr: usize,
    limit: usize,
    max_str_len: usize,
) -> AxResult<Vec<String>> {
    let mut out = Vec::new();
    if ptr == 0 {
        return Ok(out);
    }
    // `EXEC_ARG_MAX`: no point walking an array that cannot fit on a stack.
    let limit = limit.min(4096);
    for i in 0..limit {
        // `ptr` is a user value: compute the element address without wrapping.
        let elem = match i.checked_mul(8).and_then(|off| ptr.checked_add(off)) {
            Some(elem) => elem,
            None if i == 0 => return Err(AxError::BadAddress),
            None => break,
        };
        if check_user_range(elem, 8).is_err() {
            if i == 0 {
                return Err(AxError::BadAddress);
            }
            break;
        }
        let mut raw = [0u8; 8];
        match aspace.read(VirtAddr::from_usize(elem), &mut raw) {
            Ok(()) => {}
            // The array is shorter than `limit`: that is a normal `argv`, not a
            // bad address ... but an unreadable *first* element is a bad pointer.
            Err(_) if i > 0 => break,
            Err(e) => return Err(AxError::from(e)),
        }
        let p = u64::from_le_bytes(raw) as usize;
        if p == 0 {
            break;
        }
        out.push(read_c_string(aspace, p, max_str_len)?);
    }
    Ok(out)
}
