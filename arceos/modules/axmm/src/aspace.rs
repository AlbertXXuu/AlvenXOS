use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::fmt;

use axerrno::{AxError, AxResult, ax_err};
use axhal::mem::phys_to_virt;
use axhal::paging::{MappingFlags, PageTable};
use axhal::trap::PageFaultFlags;
use memory_addr::{
    MemoryAddr, PAGE_SIZE_4K, PageIter4K, PhysAddr, VirtAddr, VirtAddrRange, is_aligned_4k,
};
use memory_set::{MemoryArea, MemorySet};

use crate::backend::{Backend, alloc_frame, dealloc_frame};
use crate::cow;
use crate::mapping_err_to_ax_err;

/// The virtual memory address space.
pub struct AddrSpace {
    va_range: VirtAddrRange,
    areas: MemorySet<Backend>,
    pt: PageTable,
    /// 阶段 8: pages that are currently shared copy-on-write with another
    /// address space (4K-aligned virtual addresses).
    ///
    /// A page listed here is mapped **read-only** in this page table even
    /// though its [`MemoryArea`] says it is writable; the first store takes a
    /// page fault and [`AddrSpace::handle_cow_fault`] makes a private copy. The
    /// set is what tells a "temporarily write-protected by fork" page apart
    /// from a page an `mprotect(PROT_READ)` really made read-only.
    cow_pages: BTreeSet<usize>,
}

impl AddrSpace {
    /// Returns the address space base.
    pub const fn base(&self) -> VirtAddr {
        self.va_range.start
    }

    /// Returns the address space end.
    pub const fn end(&self) -> VirtAddr {
        self.va_range.end
    }

    /// Returns the address space size.
    pub fn size(&self) -> usize {
        self.va_range.size()
    }

    /// Returns the reference to the inner page table.
    pub const fn page_table(&self) -> &PageTable {
        &self.pt
    }

    /// Returns the root physical address of the inner page table.
    pub const fn page_table_root(&self) -> PhysAddr {
        self.pt.root_paddr()
    }

    /// Queries the mapping of `vaddr` (physical address, flags, page size).
    pub fn query(&self, vaddr: VirtAddr) -> AxResult<(PhysAddr, MappingFlags, axhal::paging::PageSize)> {
        self.pt.query(vaddr).map_err(|_| AxError::BadAddress)
    }

    /// Checks if the address space contains the given address range.
    pub fn contains_range(&self, start: VirtAddr, size: usize) -> bool {
        self.va_range
            .contains_range(VirtAddrRange::from_start_size(start, size))
    }

    /// Creates a new empty address space.
    pub(crate) fn new_empty(base: VirtAddr, size: usize) -> AxResult<Self> {
        Ok(Self {
            va_range: VirtAddrRange::from_start_size(base, size),
            areas: MemorySet::new(),
            pt: PageTable::try_new().map_err(|_| AxError::NoMemory)?,
            cow_pages: BTreeSet::new(),
        })
    }

    /// Copies page table mappings from another address space.
    ///
    /// It copies the page table entries only rather than the memory regions,
    /// usually used to copy a portion of the kernel space mapping to the
    /// user space.
    ///
    /// Returns an error if the two address spaces overlap.
    pub fn copy_mappings_from(&mut self, other: &AddrSpace) -> AxResult {
        if self.va_range.overlaps(other.va_range) {
            return ax_err!(InvalidInput, "address space overlap");
        }
        self.pt
            .cursor()
            .copy_from(&other.pt, other.base(), other.size());
        Ok(())
    }

    /// Finds a free area that can accommodate the given size.
    ///
    /// The search starts from the given hint address, and the area should be within the given limit range.
    ///
    /// Returns the start address of the free area. Returns None if no such area is found.
    pub fn find_free_area(
        &self,
        hint: VirtAddr,
        size: usize,
        limit: VirtAddrRange,
    ) -> Option<VirtAddr> {
        self.areas.find_free_area(hint, size, limit, PAGE_SIZE_4K)
    }

    /// Add a new linear mapping.
    ///
    /// See [`Backend`] for more details about the mapping backends.
    ///
    /// The `flags` parameter indicates the mapping permissions and attributes.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    pub fn map_linear(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        flags: MappingFlags,
    ) -> AxResult {
        if !self.contains_range(start_vaddr, size) {
            return ax_err!(InvalidInput, "address out of range");
        }
        if !start_vaddr.is_aligned_4k() || !start_paddr.is_aligned_4k() || !is_aligned_4k(size) {
            return ax_err!(InvalidInput, "address not aligned");
        }

        let offset = start_vaddr.as_usize() - start_paddr.as_usize();
        let area = MemoryArea::new(start_vaddr, size, flags, Backend::new_linear(offset));
        self.areas
            .map(area, &mut self.pt, false)
            .map_err(mapping_err_to_ax_err)?;
        Ok(())
    }

    /// Add a new linear mapping without checking the address range.
    ///
    /// This is similar to [`map_linear`] but skips the address range check.
    /// It is used for mapping trampoline code that needs to be at a fixed
    /// virtual address outside the normal address space range.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the mapping does not conflict with existing
    /// mappings and that the virtual address is valid for the page table.
    pub unsafe fn map_linear_unchecked(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        flags: MappingFlags,
    ) -> AxResult {
        if !start_vaddr.is_aligned_4k() || !start_paddr.is_aligned_4k() || !is_aligned_4k(size) {
            return ax_err!(InvalidInput, "address not aligned");
        }

        let offset = start_vaddr.as_usize() - start_paddr.as_usize();
        let area = MemoryArea::new(start_vaddr, size, flags, Backend::new_linear(offset));
        self.areas
            .map(area, &mut self.pt, false)
            .map_err(mapping_err_to_ax_err)?;
        Ok(())
    }

    /// Add a new linear mapping, overriding any existing page table entries.
    ///
    /// This is similar to [`map_linear_unchecked`] but first clears any existing
    /// page table entries in the target range before creating the new mapping.
    /// This is needed when `copy_mappings_from` has copied stale entries that
    /// need to be replaced with correct ones (e.g., trampoline mapping).
    ///
    /// # Safety
    ///
    /// The caller must ensure that the mapping does not conflict with existing
    /// `areas` entries and that the virtual address is valid for the page table.
    pub unsafe fn map_linear_override(
        &mut self,
        start_vaddr: VirtAddr,
        start_paddr: PhysAddr,
        size: usize,
        flags: MappingFlags,
    ) -> AxResult {
        if !start_vaddr.is_aligned_4k() || !start_paddr.is_aligned_4k() || !is_aligned_4k(size) {
            return ax_err!(InvalidInput, "address not aligned");
        }

        // First, clear any existing page table entries in the target range.
        // These may have been copied by copy_mappings_from. We only clear
        // the leaf PTE entries, not the intermediate page table pages.
        let mut cursor = self.pt.cursor();
        let mut vaddr = start_vaddr;
        let end = start_vaddr + size;
        while vaddr < end {
            // Try to unmap existing entry - only clears the leaf PTE
            let _ = cursor.unmap(vaddr);
            vaddr = vaddr + PAGE_SIZE_4K;
        }
        drop(cursor);

        // Now map the new area (this will create fresh page table entries)
        let offset = start_vaddr.as_usize() - start_paddr.as_usize();
        let area = MemoryArea::new(start_vaddr, size, flags, Backend::new_linear(offset));
        self.areas
            .map(area, &mut self.pt, false)
            .map_err(mapping_err_to_ax_err)?;
        Ok(())
    }

    /// Add a new allocation mapping.
    ///
    /// See [`Backend`] for more details about the mapping backends.
    ///
    /// The `flags` parameter indicates the mapping permissions and attributes.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    pub fn map_alloc(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
        populate: bool,
    ) -> AxResult {
        if !self.contains_range(start, size) {
            return ax_err!(InvalidInput, "address out of range");
        }
        if !start.is_aligned_4k() || !is_aligned_4k(size) {
            return ax_err!(InvalidInput, "address not aligned");
        }

        let area = MemoryArea::new(start, size, flags, Backend::new_alloc(populate));
        self.areas
            .map(area, &mut self.pt, false)
            .map_err(mapping_err_to_ax_err)?;
        Ok(())
    }

    /// 阶段 8: makes `self` a copy-on-write copy of `parent` in `[start, end)`.
    ///
    /// No user data is copied. For every page of `parent` that is mapped in
    /// that range this:
    ///
    /// 1. creates the child's [`MemoryArea`] with the parent's *logical*
    ///    permissions (so a later COW break restores them),
    /// 2. maps the very same physical frame into the child, read-only,
    /// 3. write-protects the parent's page table entry as well,
    /// 4. records the page in `cow_pages` of both address spaces and bumps the
    ///    frame's reference count (see [`crate::cow`]).
    ///
    /// Pages that are not present in the parent are simply left unmapped in the
    /// child, so holes stay holes. A page the child already maps (overlapping
    /// ranges, e.g. a program whose heap overlaps the interpreter area) is
    /// skipped, never shared twice.
    ///
    /// The parent must be locked by the caller: this writes to its page table
    /// *and* to its `cow_pages` set.
    pub fn fork_cow_range(
        &mut self,
        parent: &mut AddrSpace,
        start: VirtAddr,
        end: VirtAddr,
    ) -> AxResult<()> {
        if end <= start {
            return Ok(());
        }

        // Snapshot of what is going to be shared: (vaddr, paddr, logical flags).
        // The parent's page table must not be borrowed while the child's areas
        // and entries are created.
        let mut shared: Vec<(VirtAddr, PhysAddr, MappingFlags)> = Vec::new();
        // Ranges the parent has mapped but not touched yet (lazily populated
        // anonymous mappings / heap). They have no frame to share, so the child
        // only inherits the *descriptor* and fills its own pages on demand.
        let mut gaps: Vec<(VirtAddr, usize, MappingFlags)> = Vec::new();
        let start = start.align_down_4k();
        let end = end.align_up_4k();
        // Walk the parent's *areas* instead of the whole address range page by
        // page: the `mmap()` arena of a dynamically linked program sits far
        // above its heap, and the free space in between must not cost anything
        // here.
        let areas: Vec<(VirtAddr, VirtAddr, MappingFlags)> = parent
            .areas
            .iter()
            .filter_map(|area| {
                let a_start = area.va_range().start;
                let a_end = area.va_range().end;
                if a_end <= start || a_start >= end {
                    return None;
                }
                Some((
                    if a_start < start { start } else { a_start },
                    if a_end > end { end } else { a_end },
                    area.flags(),
                ))
            })
            .collect();
        for (a_start, a_end, flags) in areas {
            let mut gap: Option<(VirtAddr, usize, MappingFlags)> = None;
            let mut va = a_start;
            while va < a_end {
                if let Ok((paddr, pte_flags, _)) = parent.pt.query(va) {
                    if let Some(g) = gap.take() {
                        gaps.push(g);
                    }
                    // The permissions of the mapping are what the PTE says -- with
                    // one exception: a page that an *earlier* fork already shared
                    // is read-only in the page table while it is still logically
                    // writable, which is exactly what `cow_pages` records.
                    let mut logical = pte_flags;
                    if flags.contains(MappingFlags::WRITE)
                        && parent.cow_pages.contains(&va.as_usize())
                    {
                        logical |= MappingFlags::WRITE;
                    }
                    shared.push((va, paddr, logical));
                } else {
                    match gap {
                        Some((gs, gl, _)) => gap = Some((gs, gl + PAGE_SIZE_4K, flags)),
                        None => gap = Some((va, PAGE_SIZE_4K, flags)),
                    }
                }
                va += PAGE_SIZE_4K;
            }
            if let Some(g) = gap.take() {
                gaps.push(g);
            }
        }
        if shared.is_empty() && gaps.is_empty() {
            return Ok(());
        }

        // 0. Lazy (never touched) parts of the parent become lazily populated
        // areas of the child, so that they fault in a private zero page later.
        for &(gstart, gsize, gflags) in gaps.iter() {
            if self.areas.find(gstart).is_some() {
                continue;
            }
            let area = MemoryArea::new(gstart, gsize, gflags, Backend::new_alloc(false));
            self.areas
                .map(area, &mut self.pt, false)
                .map_err(mapping_err_to_ax_err)?;
        }
        if shared.is_empty() {
            return Ok(());
        }
        // Never share a page twice: a page the child already maps (the caller's
        // ranges may overlap, e.g. a heap that reaches into the interpreter
        // area) keeps the mapping it got from the earlier range.
        shared.retain(|&(va, _, _)| self.pt.query(va).is_err());
        if shared.is_empty() {
            return Ok(());
        }

        // 1. Area descriptors for the child.
        for &(va, _, logical) in shared.iter() {
            if self.areas.find(va).is_some() {
                continue;
            }
            let area = MemoryArea::new(va, PAGE_SIZE_4K, logical, Backend::new_alloc(false));
            self.areas
                .map(area, &mut self.pt, false)
                .map_err(mapping_err_to_ax_err)?;
        }

        // 2. Point the child's entries at the parent's frames, read-only.
        {
            let mut child_cursor = self.pt.cursor();
            for &(va, paddr, logical) in shared.iter() {
                let private_flags = logical - MappingFlags::WRITE;
                if let Err(e) = child_cursor.remap(va, paddr, private_flags) {
                    error!("fork_cow_range: remap {:#x} failed: {:?}", va.as_usize(), e);
                    return ax_err!(BadState, "failed to share a COW page");
                }
            }
        }

        // 3. Write-protect the parent and account the shared frames.
        {
            let mut parent_cursor = parent.pt.cursor();
            for &(va, paddr, logical) in shared.iter() {
                if logical.contains(MappingFlags::WRITE) {
                    let private_flags = logical - MappingFlags::WRITE;
                    if let Err(e) = parent_cursor.protect(va, private_flags) {
                        error!(
                            "fork_cow_range: write-protect {:#x} failed: {:?}",
                            va.as_usize(),
                            e
                        );
                        return ax_err!(BadState, "failed to write-protect a COW page");
                    }
                }
                cow::share_frame(paddr);
            }
        }

        // 4. Remember the pages that may fault on a later store.
        for &(va, _, logical) in shared.iter() {
            if logical.contains(MappingFlags::WRITE) {
                self.cow_pages.insert(va.as_usize());
                parent.cow_pages.insert(va.as_usize());
            }
        }
        Ok(())
    }

    /// 阶段 8: handles a store fault on a copy-on-write page.
    ///
    /// Returns `true` when `vaddr` was a pending COW page and now has a private,
    /// writable copy -- the faulting instruction can simply be retried. Returns
    /// `false` for an ordinary page fault, which the caller has to treat as a
    /// real fault (SIGSEGV).
    ///
    /// Only writes get here, and only pages listed in `cow_pages`: a page that
    /// an `mprotect(PROT_READ)` really made read-only is *not* in the set and
    /// therefore still faults through to `SIGSEGV`. The check-and-copy is not
    /// per-page locked; that is safe on a single hart, where the trap handler
    /// runs with interrupts disabled (the runner boots with `-smp 1`).
    pub fn handle_cow_fault(&mut self, vaddr: VirtAddr) -> bool {
        if !self.va_range.contains(vaddr) {
            return false;
        }
        let va = vaddr.align_down_4k();
        if !self.cow_pages.contains(&va.as_usize()) {
            return false;
        }
        self.break_cow(va)
    }

    /// Gives this address space a private writable copy of the COW page `va`.
    fn break_cow(&mut self, va: VirtAddr) -> bool {
        let (paddr, _, page_size) = match self.pt.query(va) {
            Ok(mapped) => mapped,
            Err(_) => return false,
        };
        // User mappings are always 4K here; a huge page would need a different
        // copy granularity, so refuse instead of corrupting its neighbours.
        if page_size.is_huge() {
            return false;
        }
        let Some(area) = self.areas.find(va) else {
            return false;
        };
        let flags = area.flags();

        let Some(frame) = alloc_frame(true) else {
            warn!("cow: out of memory while copying {:#x}", va.as_usize());
            return false;
        };
        // SAFETY: both addresses are valid, distinct 4K frames owned by this
        // kernel, and the destination was just allocated for this copy.
        unsafe {
            core::ptr::copy_nonoverlapping(
                phys_to_virt(paddr).as_ptr(),
                phys_to_virt(frame).as_mut_ptr(),
                PAGE_SIZE_4K,
            );
        }

        if let Err(e) = self.pt.cursor().remap(va, frame, flags) {
            error!("cow: remap {:#x} failed: {:?}", va.as_usize(), e);
            dealloc_frame(frame);
            return false;
        }

        self.cow_pages.remove(&va.as_usize());
        // Drop our reference to the shared frame: it is released only when the
        // last address space mapping it lets go as well.
        dealloc_frame(paddr);
        debug!(
            "cow: {:#x} copied from {:#x} to {:#x}",
            va.as_usize(),
            paddr.as_usize(),
            frame.as_usize()
        );
        true
    }

    /// 阶段 8: breaks COW for every page of `[start, start + size)`.
    ///
    /// Used by kernel writes and `mprotect()`: the kernel writes user memory
    /// through the direct map, which ignores the read-only bit of the user PTE,
    /// so it has to opt into the copy first.
    ///
    /// Returns `false` if a page could not be copied (out of memory); the caller
    /// then has to fail the operation instead of touching a frame that is still
    /// shared with another address space.
    fn break_cow_range(&mut self, start: VirtAddr, size: usize) -> bool {
        if self.cow_pages.is_empty() {
            return true;
        }
        let mut ok = true;
        let mut va = start.align_down_4k();
        let end = (start + size).align_up_4k();
        while va < end {
            if self.cow_pages.contains(&va.as_usize()) && !self.break_cow(va) {
                ok = false;
            }
            va += PAGE_SIZE_4K;
        }
        ok
    }

    /// 阶段 8: forgets the COW bookkeeping of `[start, start + size)`.
    ///
    /// Called when the range is unmapped: the frame references themselves are
    /// dropped by the mapping backend (`dealloc_frame` -> `cow::put_frame`); the
    /// only thing left to do here is to not keep stale virtual addresses in the
    /// set, which could otherwise "resurrect" a COW state for a later mapping of
    /// the same address.
    fn forget_cow_range(&mut self, start: VirtAddr, size: usize) {
        if self.cow_pages.is_empty() {
            return;
        }
        let mut va = start.align_down_4k();
        let end = (start + size).align_up_4k();
        while va < end {
            self.cow_pages.remove(&va.as_usize());
            va += PAGE_SIZE_4K;
        }
    }

    /// Removes mappings within the specified virtual address range.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    pub fn unmap(&mut self, start: VirtAddr, size: usize) -> AxResult {
        if !self.contains_range(start, size) {
            return ax_err!(InvalidInput, "address out of range");
        }
        if !start.is_aligned_4k() || !is_aligned_4k(size) {
            return ax_err!(InvalidInput, "address not aligned");
        }

        self.areas
            .unmap(start, size, &mut self.pt)
            .map_err(mapping_err_to_ax_err)?;
        self.forget_cow_range(start, size);
        Ok(())
    }

    /// To process data in this area with the given function.
    ///
    /// Now it supports reading and writing data in the given interval.
    fn process_area_data<F>(&self, start: VirtAddr, size: usize, mut f: F) -> AxResult
    where
        F: FnMut(VirtAddr, usize, usize),
    {
        if !self.contains_range(start, size) {
            return ax_err!(InvalidInput, "address out of range");
        }
        let mut cnt = 0;
        // If start is aligned to 4K, start_align_down will be equal to start_align_up.
        let end_align_up = (start + size).align_up_4k();
        for vaddr in PageIter4K::new(start.align_down_4k(), end_align_up)
            .expect("Failed to create page iterator")
        {
            let (mut paddr, _, _) = self.pt.query(vaddr).map_err(|_| AxError::BadAddress)?;

            let mut copy_size = (size - cnt).min(PAGE_SIZE_4K);

            if copy_size == 0 {
                break;
            }
            if vaddr == start.align_down_4k() && start.align_offset_4k() != 0 {
                let align_offset = start.align_offset_4k();
                copy_size = copy_size.min(PAGE_SIZE_4K - align_offset);
                paddr += align_offset;
            }
            f(phys_to_virt(paddr), cnt, copy_size);
            cnt += copy_size;
        }
        Ok(())
    }

    /// To read data from the address space.
    ///
    /// # Arguments
    ///
    /// * `start` - The start virtual address to read.
    /// * `buf` - The buffer to store the data.
    pub fn read(&self, start: VirtAddr, buf: &mut [u8]) -> AxResult {
        self.process_area_data(start, buf.len(), |src, offset, read_size| unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), buf.as_mut_ptr().add(offset), read_size);
        })
    }

    /// To write data to the address space.
    ///
    /// # Arguments
    ///
    /// * `start_vaddr` - The start virtual address to write.
    /// * `buf` - The buffer to write to the address space.
    /// 阶段 8: takes `&mut self` because a write to a copy-on-write page has to
    /// replace the mapping with a private copy first ([`Self::break_cow_range`]).
    /// The copy itself is done through the kernel direct map, which bypasses the
    /// user PTE permissions and would otherwise write into the frame shared with
    /// the forking parent as well.
    pub fn write(&mut self, start: VirtAddr, buf: &[u8]) -> AxResult {
        if !self.break_cow_range(start, buf.len()) {
            return ax_err!(NoMemory, "cannot break COW for a kernel write");
        }
        self.process_area_data(start, buf.len(), |dst, offset, write_size| unsafe {
            core::ptr::copy_nonoverlapping(buf.as_ptr().add(offset), dst.as_mut_ptr(), write_size);
        })
    }

    /// Updates mapping within the specified virtual address range.
    ///
    /// Returns an error if the address range is out of the address space or not
    /// aligned.
    pub fn protect(&mut self, start: VirtAddr, size: usize, flags: MappingFlags) -> AxResult {
        if !self.contains_range(start, size) {
            return ax_err!(InvalidInput, "address out of range");
        }
        if !start.is_aligned_4k() || !is_aligned_4k(size) {
            return ax_err!(InvalidInput, "address not aligned");
        }

        // 阶段 8: a COW page must not simply be re-protected -- if the new flags
        // allow writes, the frame would become writable in the forking process
        // too, and if they forbid them the page would stay in `cow_pages` while
        // a later COW break would hand back a *writable* copy again. Give this
        // address space a private copy first (read-only or not), then apply the
        // requested protection to that copy.
        if !self.break_cow_range(start, size) && flags.contains(MappingFlags::WRITE) {
            // The copy failed: never make a still-shared frame writable.
            return ax_err!(NoMemory, "cannot break COW for mprotect");
        }

        // TODO
        // Update the *area descriptors* as well as the page table: the
        // on-demand fault path decides from `MemoryArea::flags()` whether a
        // lazily mapped (not yet present) page may be handed out, so a
        // `mprotect()` that only rewrote existing PTEs would leave the pages of
        // a lazily reserved region permanently unusable (e.g. the guard page
        // `pthread_create()` maps with `PROT_NONE` and then `mprotect()`s to
        // `PROT_READ | PROT_WRITE` for the thread stack).
        self.areas
            .protect(
                start,
                size,
                |old_flags| {
                    // Keep the bits `mprotect()` does not control (notably
                    // `USER`) unless the caller asked for them explicitly.
                    Some(flags | (old_flags & MappingFlags::USER))
                },
                &mut self.pt,
            )
            .map_err(mapping_err_to_ax_err)?;
        Ok(())
    }

    /// Removes all mappings in the address space.
    pub fn clear(&mut self) {
        self.areas.clear(&mut self.pt).unwrap();
        self.cow_pages.clear();
    }

    /// Checks whether an access to the specified memory region is valid.
    ///
    /// Returns `true` if the memory region given by `range` is all mapped and
    /// has proper permission flags (i.e. containing `access_flags`).
    pub fn can_access_range(
        &self,
        start: VirtAddr,
        size: usize,
        access_flags: MappingFlags,
    ) -> bool {
        let mut range = VirtAddrRange::from_start_size(start, size);
        for area in self.areas.iter() {
            if area.end() <= range.start {
                continue;
            }
            if area.start() > range.start {
                return false;
            }

            // This area overlaps with the memory region
            if !area.flags().contains(access_flags) {
                return false;
            }

            range.start = area.end();
            if range.is_empty() {
                return true;
            }
        }

        false
    }

    /// Handles a page fault at the given address.
    ///
    /// `access_flags` indicates the access type that caused the page fault.
    ///
    /// Returns `true` if the page fault is handled successfully (not a real
    /// fault).
    pub fn handle_page_fault(&mut self, vaddr: VirtAddr, access_flags: PageFaultFlags) -> bool {
        if !self.va_range.contains(vaddr) {
            return false;
        }
        // 阶段 8: a store into a page that fork() shared copy-on-write is not a
        // real fault -- give this address space its own copy and let the
        // instruction be retried.
        if access_flags.contains(MappingFlags::WRITE) {
            let va = vaddr.align_down_4k();
            if self.cow_pages.contains(&va.as_usize()) {
                return self.break_cow(va);
            }
        }
        if let Some(area) = self.areas.find(vaddr) {
            let orig_flags = area.flags();
            let access_flags = MappingFlags::from_bits_truncate(access_flags.bits());
            if orig_flags.contains(access_flags) {
                return area
                    .backend()
                    .handle_page_fault(vaddr, orig_flags, &mut self.pt);
            }
        }
        false
    }
}

impl fmt::Debug for AddrSpace {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("AddrSpace")
            .field("va_range", &self.va_range)
            .field("page_table_root", &self.pt.root_paddr())
            .field("areas", &self.areas)
            .finish()
    }
}

impl Drop for AddrSpace {
    fn drop(&mut self) {
        self.clear();
    }
}
