//! Read-only zero frame used by private anonymous mappings.

use axhal::mem::virt_to_phys;
use axhal::paging::{MappingFlags, PageTable};
use memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};

use super::alloc::{alloc_frame, dealloc_frame};

#[repr(C, align(4096))]
struct ZeroPage([u8; PAGE_SIZE_4K]);

// A whole page in kernel read-only storage, outside the page allocator.
static ZERO_PAGE: ZeroPage = ZeroPage([0; PAGE_SIZE_4K]);

pub(crate) fn zero_frame() -> PhysAddr {
    virt_to_phys(VirtAddr::from_usize(ZERO_PAGE.0.as_ptr() as usize))
}

/// Replaces a PTE pointing at the zero frame with a private zeroed frame.
pub(crate) fn materialize_zero_page(
    page: VirtAddr,
    flags: MappingFlags,
    pt: &mut PageTable,
) -> bool {
    let Some(frame) = alloc_frame(true) else {
        return false;
    };
    if pt.cursor().remap(page, frame, flags).is_err() {
        dealloc_frame(frame);
        return false;
    }
    true
}
