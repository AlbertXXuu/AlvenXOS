use axalloc::global_allocator;
use axhal::mem::{phys_to_virt, virt_to_phys};
use axhal::paging::{MappingFlags, PageSize, PageTable};
use memory_addr::{MemoryAddr, PAGE_SIZE_4K, PageIter4K, PhysAddr, VirtAddr};

use super::Backend;
use crate::cow;

// ---------------------------------------------------------------------------
// Diagnostic: physical frame ownership tracking.
//
// A frame that is handed back to the page allocator twice (or handed back even
// though nobody allocated it) silently puts a page that the *byte* allocator
// may already be using back on the free list. The next user mapping can then be
// backed by the very page that holds kernel heap objects, and the user program
// overwrites the kernel heap.
//
// To catch that, every frame allocated for user mappings is recorded in a
// bitmap, and released frames are checked against it. The bitmap never
// allocates, so it stays usable even when the heap is already corrupted.
// ---------------------------------------------------------------------------
const TRACK_BASE: usize = 0x8000_0000;
const TRACK_PAGES: usize = 1 << 18; // 1 GiB / 4 KiB
const TRACK_WORDS: usize = TRACK_PAGES / 64;

static FRAME_OWNED: kspin::SpinNoIrq<[u64; TRACK_WORDS]> = kspin::SpinNoIrq::new([0; TRACK_WORDS]);

fn frame_slot(paddr: PhysAddr) -> Option<(usize, u64)> {
    let pa = paddr.as_usize();
    if pa < TRACK_BASE {
        return None;
    }
    let idx = (pa - TRACK_BASE) / PAGE_SIZE_4K;
    if idx >= TRACK_PAGES {
        return None;
    }
    Some((idx / 64, 1u64 << (idx % 64)))
}

/// Records that `paddr` changed ownership. `owned = true` when the frame was
/// just handed to a user mapping, `false` when it is given back.
fn mark_owned(paddr: PhysAddr, owned: bool) {
    let Some((word, bit)) = frame_slot(paddr) else {
        return;
    };
    let mut bits = FRAME_OWNED.lock();
    if owned {
        if bits[word] & bit != 0 {
            error!(
                "frame {:#x} allocated twice (page was already handed out)",
                paddr.as_usize()
            );
        }
        bits[word] |= bit;
    } else {
        if bits[word] & bit == 0 {
            error!(
                "frame {:#x} freed while NOT owned -- double free",
                paddr.as_usize()
            );
        }
        bits[word] &= !bit;
    }
}

/// Allocates one 4K frame for a user mapping.
pub(crate) fn alloc_frame(zeroed: bool) -> Option<PhysAddr> {
    let vaddr = VirtAddr::from(global_allocator().alloc_pages(1, PAGE_SIZE_4K).ok()?);
    if zeroed {
        unsafe { core::ptr::write_bytes(vaddr.as_mut_ptr(), 0, PAGE_SIZE_4K) };
    }
    let paddr = virt_to_phys(vaddr);
    mark_owned(paddr, true);
    Some(paddr)
}

/// Releases one 4K frame of a user mapping.
///
/// 阶段 8: with copy-on-write a frame may be mapped by several address spaces
/// (see [`crate::cow`]); it must only go back to the allocator once the last
/// one lets go. `put_frame` reports whether somebody else still maps it.
pub(crate) fn dealloc_frame(frame: PhysAddr) {
    // Diagnostic: a frame handed back here must be one the page allocator
    // actually owns -- page aligned and inside a physical RAM region. Anything
    // else means a page table entry was corrupted (or a frame was released
    // twice), and freeing it would corrupt unrelated memory.
    let pa = frame.as_usize();
    let aligned = pa & (PAGE_SIZE_4K - 1) == 0;
    let in_ram = axhal::mem::phys_ram_ranges()
        .iter()
        .any(|&(start, size)| pa >= start && pa < start + size);
    if !aligned || !in_ram {
        error!(
            "dealloc_frame: bogus frame {:#x} (aligned={}, in_ram={})",
            pa, aligned, in_ram
        );
        return;
    }
    mark_owned(frame, false);
    if cow::put_frame(frame) {
        debug!(
            "cow: frame {:#x} still shared, not freed",
            frame.as_usize()
        );
        // Still mapped by somebody else, so it is still owned.
        mark_owned(frame, true);
        return;
    }
    let vaddr = phys_to_virt(frame);
    global_allocator().dealloc_pages(vaddr.as_usize(), 1);
}

impl Backend {
    /// Creates a new allocation mapping backend.
    pub const fn new_alloc(populate: bool) -> Self {
        Self::Alloc { populate }
    }

    pub(crate) fn map_alloc(
        &self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
        pt: &mut PageTable,
        populate: bool,
    ) -> bool {
        debug!(
            "map_alloc: [{:#x}, {:#x}) {:?} (populate={})",
            start,
            start + size,
            flags,
            populate
        );
        if populate {
            // Allocate the whole range as one contiguous block. Allocating
            // one page at a time is extremely slow with the bitmap page
            // allocator (each allocation scans the bitmap and zeroes a page),
            // especially for multi-megabyte user stacks.
            let num_pages = size / PAGE_SIZE_4K;
            let block_vaddr = match global_allocator().alloc_pages(num_pages, PAGE_SIZE_4K) {
                Ok(vaddr) => VirtAddr::from_usize(vaddr),
                Err(_) => return false,
            };
            unsafe {
                core::ptr::write_bytes(block_vaddr.as_mut_ptr(), 0, size);
            }
            let block_paddr = virt_to_phys(block_vaddr);

            let mut cursor = pt.cursor();
            for (i, addr) in PageIter4K::new(start, start + size).unwrap().enumerate() {
                let frame = PhysAddr::from_usize(block_paddr.as_usize() + i * PAGE_SIZE_4K);
                if cursor.map(addr, frame, PageSize::Size4K, flags).is_err() {
                    // Mapping failed; roll back previously mapped pages and
                    // release the contiguous block.
                    for rollback_addr in PageIter4K::new(start, addr).unwrap() {
                        let _ = cursor.unmap(rollback_addr);
                    }
                    for j in 0..i {
                        mark_owned(
                            PhysAddr::from_usize(block_paddr.as_usize() + j * PAGE_SIZE_4K),
                            false,
                        );
                    }
                    global_allocator().dealloc_pages(block_vaddr.as_usize(), num_pages);
                    return false;
                }
                mark_owned(frame, true);
            }
            true
        } else {
            // Map to a empty entry for on-demand mapping.
            let flags = MappingFlags::empty();
            pt.cursor()
                .map_region(start, |_| 0.into(), size, flags, false)
                .is_ok()
        }
    }

    pub(crate) fn unmap_alloc(
        &self,
        start: VirtAddr,
        size: usize,
        pt: &mut PageTable,
        _populate: bool,
    ) -> bool {
        debug!("unmap_alloc: [{:#x}, {:#x})", start, start + size);
        for addr in PageIter4K::new(start, start + size).unwrap() {
            if let Ok((frame, _, page_size)) = pt.cursor().unmap(addr) {
                // Deallocate the physical frame if there is a mapping in the
                // page table.
                if page_size.is_huge() {
                    return false;
                }
                dealloc_frame(frame);
            }
        }
        true
    }

    pub(crate) fn handle_page_fault_alloc(
        &self,
        vaddr: VirtAddr,
        orig_flags: MappingFlags,
        pt: &mut PageTable,
        populate: bool,
    ) -> bool {
        if populate {
            false // Populated mappings should not trigger page faults.
        } else if let Some(frame) = alloc_frame(true) {
            // Allocate a physical frame lazily and map it to the fault address.
            // `vaddr` does not need to be aligned. It will be automatically
            // aligned during `pt.remap` regardless of the page size.
            let res = pt.cursor().remap(vaddr, frame, orig_flags);
            if let Err(e) = &res {
                debug!(
                    "handle_page_fault_alloc: remap failed for {:#x}: {:?}",
                    vaddr, e
                );
                dealloc_frame(frame);
            }
            res.is_ok()
        } else {
            false
        }
    }
}
