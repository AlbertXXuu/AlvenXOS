use alloc::collections::BTreeSet;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;

use axerrno::{AxError, AxResult, ax_err};
use axalloc::global_allocator;
use axhal::mem::phys_to_virt;
use axhal::paging::{MappingFlags, PageSize, PageTable, PagingError};
use axhal::trap::PageFaultFlags;
use memory_addr::{
    MemoryAddr, PAGE_SIZE_4K, PageIter4K, PhysAddr, VirtAddr, VirtAddrRange, is_aligned_4k,
};
use memory_set::{MappingBackend, MemoryArea, MemorySet};

use crate::backend::compressed::{self, CompressedPages};
use crate::backend::{
    Backend, LazyBacking, PageSource, SharedPages, alloc_frame, arch_access_flags, dealloc_frame,
    materialize_zero_page, pte_flags, zero_frame,
};
use crate::cow;
use crate::mapping_err_to_ax_err;

/// The virtual memory address space.
pub struct AddrSpace {
    va_range: VirtAddrRange,
    areas: MemorySet<Backend>,
    pt: PageTable,
    /// Virtual pages whose frames were shared by fork. Their PTEs deny writes.
    /// The area flags say whether a store fault may make a private copy.
    cow_pages: BTreeSet<usize>,
    locked_pages: BTreeSet<VirtAddr>,
    /// Some(true) locks new mapping pages on first fault instead of populating them.
    future_lock_on_fault: Option<bool>,
    membarrier_registrations: u32,
    /// Private anonymous pages with their contents stored out of the page table.
    compressed_pages: CompressedPages,
    /// The next page expected at the end of a sequential compressed read.
    compressed_read_next: Option<VirtAddr>,
}

/// A readable user frame held independently of its original virtual mapping.
pub struct PinnedUserPage(PhysAddr);

impl PinnedUserPage {
    fn retain(frame: PhysAddr) -> Self {
        if frame != zero_frame() {
            cow::retain(frame, cow::FrameReference::Pin);
        }
        Self(frame)
    }

    /// Copy a range of this frame to kernel memory.
    pub fn copy_into(&self, offset: usize, dest: &mut [u8]) {
        assert!(offset <= PAGE_SIZE_4K && dest.len() <= PAGE_SIZE_4K - offset);
        // SAFETY: the pin owns a live frame reference and the range stays in that frame.
        unsafe {
            core::ptr::copy_nonoverlapping(
                phys_to_virt(self.0 + offset).as_ptr(), dest.as_mut_ptr(), dest.len(),
            );
        }
    }
}

impl Clone for PinnedUserPage {
    fn clone(&self) -> Self { Self::retain(self.0) }
}

impl Drop for PinnedUserPage {
    fn drop(&mut self) { crate::backend::release_frame(self.0, cow::FrameReference::Pin); }
}

/// Kernel accounting for one user VMA. Page counts exclude the permanent
/// zero page and nonresident compressed pages.
pub struct MappingStats {
    pub start: VirtAddr,
    pub end: VirtAddr,
    pub flags: MappingFlags,
    pub shared: bool,
    pub file: Option<Arc<crate::FileMapping>>,
    pub resident: usize,
    pub locked: usize,
    /// Only anonymous-private mappings have complete dirty tracking.
    pub private_dirty: Option<usize>,
    pub shared_dirty: Option<usize>,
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

    /// Retain the readable RAM page containing a user address, faulting it in if needed.
    pub fn pin_user_page(&mut self, addr: VirtAddr) -> AxResult<PinnedUserPage> {
        let area = self.areas.find(addr).ok_or(AxError::BadAddress)?;
        let access = MappingFlags::READ | MappingFlags::USER;
        if !arch_access_flags(area.flags()).contains(access) || matches!(area.backend(), Backend::Linear { .. }) {
            return Err(AxError::BadAddress);
        }
        let page = addr.align_down_4k();
        if self.pt.query(page).is_err() && !self.handle_page_fault(page, access) {
            return Err(AxError::BadAddress);
        }
        match self.pt.query(page) {
            Ok((frame, flags, PageSize::Size4K)) if flags.contains(access) => Ok(PinnedUserPage::retain(frame)),
            _ => Err(AxError::BadAddress),
        }
    }

    /// Identifies a word inside an object shared by multiple address spaces.
    pub fn shared_location(&self, addr: VirtAddr) -> Option<(Arc<SharedPages>, usize)> {
        match self.areas.find(addr)?.backend() {
            Backend::Lazy { backing: LazyBacking::Shared { frames, base, offset, .. }, .. } => {
                Some((frames.clone(), offset + (addr - *base)))
            }
            _ => None,
        }
    }

    /// Checks if the address space contains the given address range.
    pub fn contains_range(&self, start: VirtAddr, size: usize) -> bool {
        start
            .checked_add(size)
            .is_some_and(|end| self.va_range.contains_range(VirtAddrRange { start, end }))
    }

    /// Creates a new empty address space.
    pub(crate) fn new_empty(base: VirtAddr, size: usize) -> AxResult<Self> {
        Ok(Self {
            va_range: VirtAddrRange::from_start_size(base, size),
            areas: MemorySet::new(),
            pt: PageTable::try_new().map_err(|_| AxError::NoMemory)?,
            cow_pages: BTreeSet::new(),
            locked_pages: BTreeSet::new(),
            future_lock_on_fault: None,
            membarrier_registrations: 0,
            compressed_pages: CompressedPages::default(),
            compressed_read_next: None,
        })
    }

    /// Returns the memory-barrier commands registered by this address space.
    pub fn membarrier_registrations(&self) -> u32 {
        self.membarrier_registrations
    }

    /// Records an additional memory-barrier registration.
    pub fn register_membarrier(&mut self, registration: u32) {
        self.membarrier_registrations |= registration;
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
        self.map_with_backend(start, size, flags, Backend::new_alloc(populate))
    }

    /// Reserves an anonymous mapping whose physical pages are shared across fork.
    pub fn map_shared(&mut self, start: VirtAddr, size: usize, flags: MappingFlags) -> AxResult {
        self.map_shared_pages(start, size, flags, Arc::new(SharedPages::new()))
    }

    /// Maps a shared backing whose pages are indexed by offset.
    pub fn map_shared_pages(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
        frames: Arc<SharedPages>,
    ) -> AxResult {
        self.map_shared_range(start, size, flags, frames, 0, true)
    }

    /// Maps an offset within a shared object, retaining the original write ceiling.
    pub fn map_shared_range(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
        frames: Arc<SharedPages>,
        offset: usize,
        may_write: bool,
    ) -> AxResult {
        if !is_aligned_4k(offset) || offset.checked_add(size).is_none() {
            return Err(AxError::InvalidInput);
        }
        self.map_with_backend(start, size, flags, Backend::new_shared(start, frames, offset, may_write))
    }

    /// Tries to prefault a newly installed mapping for MAP_POPULATE.
    pub fn populate_mapping(&mut self, start: VirtAddr, size: usize) {
        let Some(area) = self.areas.find(start) else { return };
        let backend = area.backend();
        let flags = area.flags();
        if !matches!(backend, Backend::Lazy { .. })
            || !flags.intersects(MappingFlags::READ | MappingFlags::WRITE | MappingFlags::EXECUTE)
        {
            return;
        }
        // Give writable private mappings their own frames up front.
        let access = if flags.contains(MappingFlags::WRITE) && !backend.is_shared() {
            MappingFlags::WRITE
        } else {
            MappingFlags::READ
        };
        for page in PageIter4K::new(start, start + size).into_iter().flatten() {
            if !backend.handle_page_fault(page, flags, access, &mut self.pt).unwrap_or(false) {
                break;
            }
        }
    }

    /// Faults in an existing user range for MADV_POPULATE_READ/WRITE.
    pub fn populate_user_range(&mut self, range: VirtAddrRange, write: bool) -> AxResult {
        let access = MappingFlags::USER | if write { MappingFlags::WRITE } else { MappingFlags::READ };
        let pages = PageIter4K::new(range.start, range.end).ok_or(AxError::InvalidInput)?;
        for page in pages {
            let area = self.areas.find(page).ok_or(AxError::NoMemory)?;
            if !area.flags().contains(access) || matches!(area.backend(), Backend::Linear { .. }) {
                return Err(AxError::InvalidInput);
            }
            // A resident COW or zero page still needs a write fault to become writable.
            if self.pt.query(page).is_ok_and(|(_, flags, _)| flags.contains(access)) {
                continue;
            }
            if !self.resolve_page_fault(page, access).map_err(|_| AxError::BadAddress)? {
                return Err(AxError::NoMemory);
            }
        }
        Ok(())
    }

    /// Reserves private pages initialized from `source` on first access.
    pub fn map_image(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
        source: Arc<dyn PageSource>,
    ) -> AxResult {
        self.map_with_backend(
            start,
            size,
            flags,
            Backend::new_lazy(LazyBacking::Image(source)),
        )
    }

    /// Maps file data with a retained identity for procfs.
    pub fn map_file(&mut self, start: VirtAddr, size: usize, flags: MappingFlags,
                    mut backend: Backend, file: crate::FileMapping) -> AxResult {
        backend.set_file(Some(Arc::new(file)));
        self.map_with_backend(start, size, flags, backend)
    }

    /// Contiguous runs of backed, readable user pages for a postmortem image.
    /// Device and kernel mappings are excluded. Unpopulated holes have no payload.
    pub fn core_ranges(&self) -> AxResult<Vec<(VirtAddr, usize, MappingFlags)>> {
        let mut ranges: Vec<(VirtAddr, usize, MappingFlags)> = Vec::new();
        for area in self.areas.iter() {
            let flags = area.flags();
            if !flags.contains(MappingFlags::USER | MappingFlags::READ)
                || matches!(area.backend(), Backend::Linear { .. }) { continue; }
            let span = VirtAddrRange { start: area.start(), end: area.end() };
            let mut pages = Vec::new();
            area.backend().for_each_resident(span, |page| {
                if self.pt.query(page).is_ok_and(|(frame, _, _)| frame != zero_frame()) {
                    pages.try_reserve(1).map_err(|_| AxError::NoMemory)?;
                    pages.push(page);
                }
                Ok(())
            })?;
            for page in self.compressed_pages.in_range(span) {
                pages.try_reserve(1).map_err(|_| AxError::NoMemory)?;
                pages.push(page);
            }
            pages.sort_unstable();
            pages.dedup();
            for page in pages {
                if let Some((start, size, old_flags)) = ranges.last_mut() {
                    if *old_flags == flags && *start + *size == page { *size += PAGE_SIZE_4K; continue; }
                }
                ranges.try_reserve(1).map_err(|_| AxError::NoMemory)?;
                ranges.push((page, PAGE_SIZE_4K, flags));
            }
        }
        Ok(ranges)
    }

    /// Counts resident PTEs without faulting pages into the address space.
    pub fn mapping_stats(&self) -> AxResult<Vec<MappingStats>> {
        let mut stats = Vec::new();
        for area in self.areas.iter().filter(|a| a.flags().contains(MappingFlags::USER)) {
            let backend = area.backend();
            let anonymous = matches!(backend, Backend::Lazy {
                backing: LazyBacking::Anonymous, file: None, .. });
            let range = VirtAddrRange { start: area.start(), end: area.end() };
            let mut resident = 0;
            let mut locked = 0;
            let mut private_dirty = 0;
            let mut shared_dirty = 0;
            if matches!(backend, Backend::Linear { .. }) {
                continue; // device and supervisor linear maps are not process RSS
            }
            backend.for_each_resident(range, |page| {
                let (frame, _, _) = self.pt.query(page).map_err(|_| AxError::BadState)?;
                if frame != zero_frame() {
                    resident += 1;
                    locked += usize::from(self.locked_pages.contains(&page));
                    // Private anonymous demand reads use the global zero
                    // frame. A real page is installed for a user or kernel
                    // write, including pages brought back from compression.
                    if anonymous {
                        if crate::cow::ref_count(frame) == 1 { private_dirty += 1; }
                        else { shared_dirty += 1; }
                    }
                }
                Ok(())
            })?;
            stats.push(MappingStats { start: range.start, end: range.end, flags: area.flags(),
                shared: backend.is_shared(), file: backend.file().cloned(), resident,
                locked,
                private_dirty: anonymous.then_some(private_dirty),
                shared_dirty: anonymous.then_some(shared_dirty) });
        }
        Ok(stats)
    }

    fn map_with_backend(
        &mut self,
        start: VirtAddr,
        size: usize,
        flags: MappingFlags,
        backend: Backend,
    ) -> AxResult {
        if !self.contains_range(start, size) {
            return ax_err!(InvalidInput, "address out of range");
        }
        if !start.is_aligned_4k() || !is_aligned_4k(size) {
            return ax_err!(InvalidInput, "address not aligned");
        }

        let area = MemoryArea::new(start, size, flags, backend);
        self.areas
            .map(area, &mut self.pt, false)
            .map_err(mapping_err_to_ax_err)?;
        Ok(())
    }

    /// Resizes a user mapping, optionally relocating it or replacing a target range.
    pub fn remap(
        &mut self,
        old: VirtAddrRange,
        new_size: usize,
        in_place: Option<VirtAddrRange>,
        move_area: Option<VirtAddrRange>,
        fixed: Option<VirtAddrRange>,
    ) -> AxResult<VirtAddr> {
        let area = self.areas.find(old.start).ok_or(AxError::BadAddress)?;
        let flags = area.flags();
        if !flags.contains(MappingFlags::USER) {
            return Err(AxError::BadAddress);
        }
        let backend = area.backend().clone();
        let mut end = area.end();
        while end < old.end {
            // An earlier in-place growth may have added a separate descriptor
            // for the same backing. A separately created mapping is a boundary.
            let next = self.areas.find(end).ok_or(AxError::BadAddress)?;
            if next.flags() != flags || !backend.same_lazy_mapping(next.backend()) {
                return Err(AxError::BadAddress);
            }
            end = next.end();
        }

        if let Some(target) = fixed {
            if target.overlaps(old) {
                return Err(AxError::InvalidInput);
            }
            let locked = self.locked_pages.range(old.start..old.end).count();
            if locked != 0 {
                let anonymous = matches!(&backend, Backend::Lazy {
                    backing: LazyBacking::Anonymous, file: None, ..
                });
                if !anonymous || new_size != old.size() || locked != new_size / PAGE_SIZE_4K {
                    return Err(AxError::OperationNotSupported);
                }
            }
            self.move_mapping(old, target, flags, &backend, true)?;
            if locked != 0 {
                // move_mapping keeps the same frames and removes the old virtual
                // lock records. Charge their new addresses only after it commits.
                self.record_locked_range(target);
            }
            return Ok(target.start);
        }

        if new_size <= old.size() {
            if new_size < old.size() {
                self.unmap(old.start + new_size, old.size() - new_size)?;
            }
            return Ok(old.start);
        }
        if self.locked_pages.range(old.start..old.end).next().is_some() {
            return Err(AxError::OperationNotSupported);
        }
        if let Some(range) = in_place {
            let tail = VirtAddrRange { start: old.end, end: range.end };
            if !self.areas.overlaps(tail) {
                backend.validate_remap(old.start, new_size)?;
                self.map_with_backend(tail.start, tail.size(), flags, backend)?;
                return Ok(old.start);
            }
        }

        let limit = move_area.ok_or(AxError::NoMemory)?;
        let new_start = self
            .find_free_area(limit.start, new_size, limit)
            .filter(|addr| addr.checked_add(new_size).is_some_and(|end| end <= limit.end))
            .ok_or(AxError::NoMemory)?;
        let target = VirtAddrRange::from_start_size(new_start, new_size);
        self.move_mapping(old, target, flags, &backend, false)?;
        Ok(new_start)
    }

    fn move_mapping(
        &mut self,
        old: VirtAddrRange,
        target: VirtAddrRange,
        flags: MappingFlags,
        backend: &Backend,
        replace: bool,
    ) -> AxResult {
        let kept = VirtAddrRange::from_start_size(old.start, old.size().min(target.size()));
        let relocated = backend.relocated(old.start, target.start, target.size())?;
        if replace {
            self.prepare_replacement(old, kept, target, backend)?;
            self.unmap(target.start, target.size())?;
        }
        self.map_with_backend(target.start, target.size(), flags, relocated.clone())?;

        // Install aliases before releasing the source. A failed movable
        // allocation drops only the new aliases and leaves the source usable.
        let mapped = {
            let mut cursor = self.pt.cursor();
            backend.for_each_resident(kept, |page| {
                let (frame, flags, PageSize::Size4K) =
                    cursor.query(page).map_err(|_| AxError::BadState)?
                else {
                    return Err(AxError::BadState);
                };
                let new_page = target.start + (page - old.start);
                cursor
                    .map(new_page, frame, PageSize::Size4K, flags)
                    .map_err(|_| AxError::NoMemory)?;
                relocated.record_inherited_page(new_page);
                if !relocated.is_shared() && frame != zero_frame() {
                    cow::share_frame(frame);
                }
                if self.cow_pages.contains(&page.as_usize()) {
                    self.cow_pages.insert(new_page.as_usize());
                }
                Ok(())
            })
        };
        if let Err(error) = mapped {
            self.unmap(target.start, target.size())?;
            return Err(error);
        }

        let compressed: Vec<_> = self
            .compressed_pages
            .in_range(kept)
            .filter_map(|page| {
                let offset = page - old.start;
                self.compressed_pages.get(page).map(|data| (offset, data.clone()))
            })
            .collect();
        for (offset, data) in compressed {
            self.compressed_pages.insert(target.start + offset, data);
        }
        self.unmap(old.start, old.size())?;
        Ok(())
    }

    fn prepare_replacement(
        &mut self,
        old: VirtAddrRange,
        kept: VirtAddrRange,
        target: VirtAddrRange,
        backend: &Backend,
    ) -> AxResult {
        for area in self.areas.iter().filter(|area| area.va_range().overlaps(target)) {
            if !area.flags().contains(MappingFlags::USER)
                || matches!(area.backend(), Backend::Linear { .. })
            {
                return Err(AxError::PermissionDenied);
            }
            let part = VirtAddrRange {
                start: target.start.max(area.start()),
                end: target.end.min(area.end()),
            };
            area.backend().for_each_resident(part, |page| {
                if matches!(self.pt.query(page), Ok((_, _, PageSize::Size4K))) {
                    Ok(())
                } else {
                    Err(AxError::BadState)
                }
            })?;
        }

        // The cursor keeps intermediate tables for the address space's lifetime.
        // Allocate any missing destination tables before removing mappings.
        // A temporary supervisor-only leaf reserves the slots without exposing
        // a user alias or retaining a reference to the source frame.
        let mut cursor = self.pt.cursor();
        backend.for_each_resident(old, |page| {
            let (frame, _, PageSize::Size4K) =
                cursor.query(page).map_err(|_| AxError::BadState)?
            else {
                return Err(AxError::BadState);
            };
            if !kept.contains(page) {
                return Ok(());
            }
            let new_page = target.start + (page - kept.start);
            match cursor.query(new_page) {
                Ok((_, _, PageSize::Size4K)) => Ok(()),
                Err(PagingError::NotMapped) => {
                    cursor
                        .map(new_page, frame, PageSize::Size4K, MappingFlags::READ)
                        .map_err(|error| match error {
                            PagingError::NoMemory => AxError::NoMemory,
                            _ => AxError::BadState,
                        })?;
                    cursor.unmap(new_page).map_err(|_| AxError::BadState)?;
                    Ok(())
                }
                _ => Err(AxError::BadState),
            }
        })
    }

    /// Inherits the parent's mappings in `[start, end)` during fork.
    ///
    /// A child area inherits the parent permissions. Only resident pages
    /// receive PTEs. Private areas use copy-on-write. Shared areas retain
    /// their backing object even when neither process has touched a page yet.
    /// Existing child mappings are preserved.
    pub fn fork_cow_range(
        &mut self,
        parent: &mut AddrSpace,
        start: VirtAddr,
        end: VirtAddr,
    ) -> AxResult<()> {
        if end <= start {
            return Ok(());
        }

        let start = start.align_down_4k();
        let end = end.align_up_4k();
        let mut gaps = Vec::new();
        let mut next = start;
        for area in self.areas.iter() {
            if area.end() <= next {
                continue;
            }
            if area.start() >= end {
                break;
            }
            if next < area.start() {
                gaps.push(VirtAddrRange { start: next, end: area.start() });
            }
            next = area.end();
        }
        if next < end {
            gaps.push(VirtAddrRange { start: next, end });
        }

        // Both streams are sorted by address. Copy only the intersections
        // between the parent's areas and the child's unoccupied ranges.
        let mut gaps = gaps.into_iter().peekable();
        for area in parent.areas.iter() {
            while let Some(&gap) = gaps.peek() {
                if gap.end <= area.start() {
                    gaps.next();
                    continue;
                }
                if gap.start >= area.end() {
                    break;
                }
                let range = VirtAddrRange {
                    start: gap.start.max(area.start()),
                    end: gap.end.min(area.end()),
                };
                let logical = area.flags();
                let backend = area.backend().fork_lazy();
                let shared = backend.is_shared();
                let child_flags = pte_flags(if shared {
                    logical
                } else {
                    arch_access_flags(logical) - MappingFlags::WRITE
                });
                self.areas
                    .map(
                        MemoryArea::new(range.start, range.size(), logical, backend.clone()),
                        &mut self.pt,
                        false,
                    )
                    .map_err(mapping_err_to_ax_err)?;
                self.compressed_pages.inherit(&parent.compressed_pages, range);

                let mut parent_cursor = parent.pt.cursor();
                let mut child_cursor = self.pt.cursor();
                area.backend().for_each_resident(range, |page| {
                    let (frame, _, PageSize::Size4K) =
                        parent_cursor.query(page).map_err(|_| AxError::BadState)?
                    else {
                        return Err(AxError::BadState);
                    };
                    if frame == zero_frame() {
                        // The new area can fault in the zero frame itself.
                        return Ok(());
                    }
                    if !shared
                        && logical.contains(MappingFlags::WRITE)
                        && !parent.cow_pages.contains(&page.as_usize())
                    {
                        parent_cursor.protect(page, child_flags).map_err(|_| AxError::BadState)?;
                        parent.cow_pages.insert(page.as_usize());
                    }

                    child_cursor
                        .map(page, frame, PageSize::Size4K, child_flags)
                        .map_err(|_| AxError::NoMemory)?;
                    backend.record_inherited_page(page);
                    if !shared {
                        // Account the child PTE even if the next page fails to map.
                        cow::share_frame(frame);
                        self.cow_pages.insert(page.as_usize());
                        parent.cow_pages.insert(page.as_usize());
                    }
                    Ok(())
                })?;
                if gap.end > area.end() {
                    break;
                }
                gaps.next();
            }
        }
        Ok(())
    }

    /// Reports resident pages without faulting anything into the address space.
    pub fn mincore(&self, range: VirtAddrRange) -> AxResult<Vec<u8>> {
        let size = range.size();
        if !self.contains_range(range.start, size)
            || !self.can_access_range(range.start, size, MappingFlags::USER)
        {
            return Err(AxError::NoMemory);
        }
        let mut resident = Vec::new();
        resident.try_reserve_exact(size / PAGE_SIZE_4K).map_err(|_| AxError::NoMemory)?;
        let pages = PageIter4K::new(range.start, range.end).ok_or(AxError::InvalidInput)?;
        for page in pages {
            let shared_resident = || {
                self.shared_location(page).is_some_and(|(frames, offset)| frames.resident_at(offset))
            };
            resident.push(u8::from(self.pt.query(page).is_ok() || shared_resident()));
        }
        Ok(resident)
    }

    /// Counts pages covered by mlock or mlock2 in this address space.
    pub fn locked_pages(&self) -> usize {
        self.locked_pages.len()
    }

    /// Returns pagemap status bits without revealing physical frame numbers.
    pub fn read_pagemap(&self, offset: u64, count: usize) -> AxResult<Vec<u8>> {
        const ENTRY_SIZE: usize = 8;
        const PRESENT: u64 = 1 << 63;
        const COMPRESSED: u64 = 1 << 62;
        const FILE_OR_SHARED: u64 = 1 << 61;
        if offset % ENTRY_SIZE as u64 != 0 || count % ENTRY_SIZE != 0 {
            return Err(AxError::InvalidInput);
        }
        let start = offset / ENTRY_SIZE as u64;
        let limit = (self.end().as_usize() / PAGE_SIZE_4K) as u64;
        let entries = limit.saturating_sub(start).min((count / ENTRY_SIZE) as u64) as usize;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(entries * ENTRY_SIZE).map_err(|_| AxError::NoMemory)?;
        for index in start..start + entries as u64 {
            let addr = VirtAddr::from_usize(index as usize * PAGE_SIZE_4K);
            let mut entry = 0u64;
            if let Some(area) = self.areas.find(addr).filter(|area| area.flags().contains(MappingFlags::USER)) {
                if self.pt.query(addr).is_ok() {
                    entry = PRESENT;
                    if area.backend().is_shared() { entry |= FILE_OR_SHARED; }
                } else if self.compressed_pages.get(addr).is_some() { entry = COMPRESSED; }
            }
            bytes.extend_from_slice(&entry.to_ne_bytes());
        }
        Ok(bytes)
    }

    /// Locks pages in this address space. A fork's new address space starts
    /// with an empty lock set, even when it inherits the resident frames.
    pub fn lock_pages(&mut self, range: VirtAddrRange, limit: u64, on_fault: bool) -> AxResult {
        if !self.contains_range(range.start, range.size())
            || !self.can_access_range(range.start, range.size(), MappingFlags::USER)
        {
            return Err(AxError::NoMemory);
        }
        let overlap = self.locked_pages.range(range.start..range.end).count();
        let total = self.locked_pages.len() - overlap + range.size() / PAGE_SIZE_4K;
        if total as u64 > limit / PAGE_SIZE_4K as u64 {
            return Err(AxError::NoMemory);
        }
        if !on_fault {
            self.prefault_locked_range(range)?;
        }
        self.record_locked_range(range);
        Ok(())
    }

    /// Applies mlockall to existing user mappings, subsequent mappings, or both.
    pub fn lock_all(
        &mut self,
        current: bool,
        future: bool,
        on_fault: bool,
        limit: u64,
    ) -> AxResult {
        if current {
            let mut ranges = Vec::new();
            let mut page_count = 0;
            for area in self
                .areas
                .iter()
                .filter(|area| area.flags().contains(MappingFlags::USER))
            {
                page_count += area.size() / PAGE_SIZE_4K;
                if page_count as u64 > limit / PAGE_SIZE_4K as u64 {
                    return Err(AxError::NoMemory);
                }
                ranges.try_reserve(1).map_err(|_| AxError::NoMemory)?;
                ranges.push(area.va_range());
            }
            // All checks precede lock and mode changes. Populating inaccessible
            // or unavailable pages is best-effort, as with Linux mlockall.
            for range in ranges {
                self.record_locked_range(range);
                if !on_fault {
                    let _ = self.prefault_locked_range(range);
                }
            }
        }
        self.future_lock_on_fault = future.then_some(on_fault);
        Ok(())
    }

    /// Clears current locks and the default for new mappings.
    pub fn unlock_all(&mut self) {
        self.locked_pages.clear();
        self.future_lock_on_fault = None;
    }

    /// Checks the limit before a mapping operation can replace existing VMAs.
    pub fn future_lock_fits(&self, size: usize, limit: impl FnOnce() -> u64) -> bool {
        self.future_lock_on_fault.is_none()
            || (self.locked_pages.len() + size / PAGE_SIZE_4K) as u64
                <= limit() / PAGE_SIZE_4K as u64
    }

    /// Locks a newly mapped range after the caller has checked its quota.
    pub fn apply_future_lock(&mut self, range: VirtAddrRange) {
        if let Some(on_fault) = self.future_lock_on_fault {
            self.record_locked_range(range);
            if !on_fault {
                let _ = self.prefault_locked_range(range);
            }
        }
    }

    fn record_locked_range(&mut self, range: VirtAddrRange) {
        let pages = PageIter4K::new(range.start, range.end).expect("lock ranges are page-aligned");
        self.locked_pages.extend(pages);
    }

    fn prefault_locked_range(&mut self, range: VirtAddrRange) -> AxResult {
        let pages = PageIter4K::new(range.start, range.end).ok_or(AxError::InvalidInput)?;
        for page in pages {
            if self.pt.query(page).is_ok() {
                continue;
            }
            let flags = self.areas.find(page).ok_or(AxError::NoMemory)?.flags();
            let Some(access) = [MappingFlags::WRITE, MappingFlags::READ, MappingFlags::EXECUTE]
                .into_iter()
                .find(|flag| flags.contains(*flag))
            else {
                continue;
            };
            if !self.handle_page_fault(page, access | MappingFlags::USER) {
                return Err(AxError::NoMemory);
            }
        }
        Ok(())
    }

    pub fn unlock_pages(&mut self, range: VirtAddrRange) -> AxResult {
        if !self.contains_range(range.start, range.size())
            || !self.can_access_range(range.start, range.size(), MappingFlags::USER)
        {
            return Err(AxError::NoMemory);
        }
        self.remove_locks(range);
        Ok(())
    }

    fn remove_locks(&mut self, range: VirtAddrRange) {
        while let Some(page) = self.locked_pages.range(range.start..range.end).next().copied() {
            self.locked_pages.remove(&page);
        }
    }

    /// Drops resident pages from faultable mappings while leaving their
    /// address ranges, protections and backing objects in place.
    pub fn discard_advised_pages(&mut self, range: VirtAddrRange) -> AxResult {
        if !self.contains_range(range.start, range.size())
            || !self.can_access_range(range.start, range.size(), MappingFlags::USER)
        {
            return Err(AxError::NoMemory);
        }
        if self.locked_pages.range(range.start..range.end).next().is_some() {
            return Err(AxError::InvalidInput);
        }
        let overlaps = |area: &MemoryArea<Backend>| area.start() < range.end && area.end() > range.start;
        if self.areas.iter().filter(|area| overlaps(area))
            .any(|area| !matches!(area.backend(), Backend::Lazy { .. }))
        {
            // Eager mappings have no backing object to reconstruct their pages.
            return Err(AxError::InvalidInput);
        }
        for area in self.areas.iter().filter(|area| overlaps(area)) {
            let start = range.start.max(area.start());
            let len = range.end.min(area.end()) - start;
            if !area.backend().unmap(start, len, &mut self.pt) {
                return Err(AxError::BadState);
            }
        }
        self.forget_cow_range(range.start, range.size());
        self.compressed_pages.remove_range(range);
        self.compressed_read_next = None;
        Ok(())
    }

    /// Reclaims compressible private pages in a range chosen by the program.
    pub fn page_out(&mut self, range: VirtAddrRange) -> AxResult {
        self.page_out_range(range, axhal::cpu_num() == 1)
    }

    /// Reclaims private pages while this address space is inactive on all CPUs.
    ///
    /// # Safety
    /// No CPU may use this user page table during the call. A CPU that next
    /// activates it must invalidate any translations cached before the call.
    pub unsafe fn page_out_inactive(&mut self, range: VirtAddrRange) -> AxResult {
        self.page_out_range(range, true)
    }

    fn page_out_range(&mut self, range: VirtAddrRange, can_snapshot: bool) -> AxResult {
        if range.is_empty() {
            return Ok(());
        }
        if !range.start.is_aligned_4k() || !range.end.is_aligned_4k() {
            return ax_err!(InvalidInput, "page-out range is not aligned");
        }
        if !self.can_access_range(range.start, range.size(), MappingFlags::USER) {
            return ax_err!(NoMemory, "page-out range includes an unmapped page");
        }
        // A running peer on another CPU would need a TLB shootdown before
        // snapshotting the page and again before releasing its frame.
        if !can_snapshot {
            return Ok(());
        }
        self.compressed_read_next = None;

        for area in self.areas.iter() {
            let Backend::Lazy { resident, backing: LazyBacking::Anonymous, .. } = area.backend() else {
                continue;
            };
            let mut next = range.start.max(area.start());
            let end = range.end.min(area.end());
            while next < end {
                let mut resident = resident.lock();
                let Some(page) = resident.range(next..end).next().copied() else {
                    break;
                };
                next = page + PAGE_SIZE_4K;
                let (frame, _, PageSize::Size4K) =
                    self.pt.query(page).map_err(|_| AxError::BadState)?
                else {
                    return Err(AxError::BadState);
                };
                if frame == zero_frame() || cow::is_pinned(frame)
                    || self.cow_pages.contains(&page.as_usize()) || self.locked_pages.contains(&page)
                {
                    continue;
                }

                // Leave room to grow the byte allocator on demand.
                let allocator = global_allocator();
                let free_heap = allocator.available_bytes();
                if free_heap < PAGE_SIZE_4K
                    && allocator.available_pages()
                        < (free_heap + allocator.used_bytes()).next_power_of_two() / PAGE_SIZE_4K
                {
                    return Ok(());
                }
                // SAFETY: this is a resident, unpinned private 4K frame. If the
                // address space isn't inactive, the one CPU is held by the IRQ guard.
                let bytes = unsafe { &*(phys_to_virt(frame).as_ptr() as *const [u8; PAGE_SIZE_4K]) };
                let Some(data) = compressed::compress(bytes) else {
                    continue;
                };
                self.compressed_pages.insert(page, data);
                if self.pt.cursor().unmap(page).is_err() {
                    self.compressed_pages.remove(page);
                    return Err(AxError::BadState);
                }
                resident.remove(&page);
                dealloc_frame(frame);
            }
        }
        Ok(())
    }

    /// Restores a compressed page plus up to `ahead` neighbors in the same area.
    /// Returns the first unrestored address. Once the first page is restored,
    /// running out of pages during read-ahead does not fail the original fault.
    fn restore_compressed_pages(&mut self, start: VirtAddr, ahead: usize) -> AxResult<VirtAddr> {
        let area = self.areas.find(start).ok_or(AxError::BadAddress)?;
        let flags = pte_flags(area.flags());
        let mut cursor = self.pt.cursor();
        let mut next = start;
        for _ in 0..=ahead {
            if next >= area.end() {
                break;
            }
            let Some(data) = self.compressed_pages.get(next) else {
                break;
            };
            let Some(frame) = alloc_frame(true) else {
                break;
            };
            // SAFETY: the allocator returned an initialized, private frame.
            let bytes = unsafe {
                &mut *(phys_to_virt(frame).as_mut_ptr() as *mut [u8; PAGE_SIZE_4K])
            };
            compressed::decompress(data, bytes);
            if cursor.map(next, frame, PageSize::Size4K, flags).is_err() {
                dealloc_frame(frame);
                break;
            }
            area.backend().record_resident(next);
            self.compressed_pages.remove(next);
            next += PAGE_SIZE_4K;
        }
        if next == start {
            Err(AxError::NoMemory)
        } else {
            Ok(next)
        }
    }

    fn restore_compressed_fault(&mut self, page: VirtAddr, access: MappingFlags) -> bool {
        const MAX_READ_AHEAD: usize = 15;
        let read = access.contains(MappingFlags::READ)
            && !access.intersects(MappingFlags::WRITE | MappingFlags::EXECUTE);
        let ahead = if read && self.compressed_read_next == Some(page) {
            // Attempt at most a small fraction of the currently free frames.
            (global_allocator().available_pages() / 64).min(MAX_READ_AHEAD)
        } else {
            0
        };
        let restored = self.restore_compressed_pages(page, ahead);
        self.compressed_read_next = if read { restored.as_ref().ok().copied() } else { None };
        restored.is_ok()
    }

    /// 阶段 8: handles a store fault on a copy-on-write page.
    ///
    /// Returns `true` when `vaddr` was a pending COW page and now has a private,
    /// writable copy -- the faulting instruction can simply be retried. Returns
    /// `false` for an ordinary page fault, which the caller has to treat as a
    /// real fault (SIGSEGV).
    ///
    /// The memory area's logical permissions must allow the faulting write.
    pub fn handle_cow_fault(&mut self, vaddr: VirtAddr) -> bool {
        if !self.va_range.contains(vaddr) {
            return false;
        }
        let va = vaddr.align_down_4k();
        if !self.cow_pages.contains(&va.as_usize()) {
            return false;
        }
        let Some(area) = self.areas.find(va) else {
            return false;
        };
        if !area.flags().contains(MappingFlags::WRITE) {
            return false;
        }
        self.break_cow(va)
    }

    /// Gives this address space a private copy of the COW page `va`.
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

        if let Err(e) = self.pt.cursor().remap(va, frame, pte_flags(flags)) {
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
        if size == 0 || self.cow_pages.is_empty() {
            return true;
        }
        let start_page = start.align_down_4k().as_usize();
        let end = start + size;
        while let Some(page) = self.cow_pages.range(start_page..end.as_usize()).next().copied() {
            if !self.break_cow(VirtAddr::from_usize(page)) {
                return false;
            }
        }
        true
    }

    /// 阶段 8: forgets the COW bookkeeping of `[start, start + size)`.
    ///
    /// Called when the range is unmapped: the frame references themselves are
    /// dropped by the mapping backend (`dealloc_frame` -> `cow::put_frame`); the
    /// only thing left to do here is to not keep stale virtual addresses in the
    /// set, which could otherwise "resurrect" a COW state for a later mapping of
    /// the same address.
    fn forget_cow_range(&mut self, start: VirtAddr, size: usize) {
        if size == 0 || self.cow_pages.is_empty() {
            return;
        }
        let start_page = start.align_down_4k().as_usize();
        let end = start + size;
        while let Some(page) = self.cow_pages.range(start_page..end.as_usize()).next().copied() {
            self.cow_pages.remove(&page);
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
        let range = VirtAddrRange::from_start_size(start, size);
        self.remove_locks(range);
        self.compressed_pages.remove_range(range);
        self.compressed_read_next = None;
        Ok(())
    }

    /// Visits the portion of each virtual page covered by a byte buffer.
    fn process_area_data<F>(&self, start: VirtAddr, size: usize, mut f: F) -> AxResult
    where
        F: FnMut(VirtAddr, usize, usize, usize) -> AxResult,
    {
        if !self.contains_range(start, size) {
            return ax_err!(InvalidInput, "address out of range");
        }
        if size == 0 {
            return Ok(());
        }
        let mut offset = 0;
        let first_page = start.align_down_4k();
        let end_align_up = (start + size).align_up_4k();
        for page in PageIter4K::new(first_page, end_align_up).ok_or(AxError::BadAddress)? {
            let page_offset = if page == first_page {
                start.align_offset_4k()
            } else {
                0
            };
            let len = (size - offset).min(PAGE_SIZE_4K - page_offset);
            f(page, page_offset, offset, len)?;
            offset += len;
        }
        Ok(())
    }

    fn read_page(&self, page: VirtAddr, page_offset: usize, dest: &mut [u8]) -> AxResult {
        if let Ok((frame, _, _)) = self.pt.query(page) {
            // SAFETY: the frame is present and the copy stays within the page.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    phys_to_virt(frame + page_offset).as_ptr(),
                    dest.as_mut_ptr(),
                    dest.len(),
                );
            }
        } else if let Some(data) = self.compressed_pages.get(page) {
            compressed::read(data, page_offset, dest);
        } else if !self.areas.find(page).is_some_and(|area| {
            let backend = area.backend();
            (!backend.is_shared() || area.flags().contains(MappingFlags::READ))
                && backend.read_unmapped(page + page_offset, dest)
        })
        {
            return Err(AxError::BadAddress);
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
        self.process_area_data(start, buf.len(), |page, page_offset, offset, len| {
            self.read_page(page, page_offset, &mut buf[offset..offset + len])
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
        if buf.is_empty() {
            return Ok(());
        }
        if !self.contains_range(start, buf.len()) {
            return ax_err!(InvalidInput, "address out of range");
        }
        if !self.break_cow_range(start, buf.len()) {
            return ax_err!(NoMemory, "cannot break COW for a kernel write");
        }
        // Direct kernel copies bypass PTE write permissions.
        let end = (start + buf.len()).align_up_4k();
        for page in PageIter4K::new(start.align_down_4k(), end).ok_or(AxError::BadAddress)? {
            if self.compressed_pages.get(page).is_some() {
                self.restore_compressed_pages(page, 0)?;
                continue;
            }
            let Ok((frame, _, _)) = self.pt.query(page) else {
                let area = self.areas.find(page).ok_or(AxError::BadAddress)?;
                // A kernel copy into argv or a signal frame can be the first
                // write to a demand-paged user stack.
                if area.backend().page_source().is_none()
                    && !area.backend().is_shared()
                    && !area.flags().contains(MappingFlags::WRITE | MappingFlags::USER)
                {
                    return Err(AxError::BadAddress);
                }
                if !area.backend().handle_page_fault(
                    page, area.flags(), MappingFlags::WRITE, &mut self.pt,
                ).map_err(|_| AxError::BadAddress)? {
                    return Err(AxError::NoMemory);
                }
                continue;
            };
            if frame == zero_frame() {
                let area = self.areas.find(page).ok_or(AxError::BadAddress)?;
                if !materialize_zero_page(page, pte_flags(area.flags()), &mut self.pt) {
                    return ax_err!(NoMemory, "cannot allocate a private zero page");
                }
            }
        }
        self.process_area_data(start, buf.len(), |page, page_offset, offset, len| {
            let (frame, _, _) = self.pt.query(page).map_err(|_| AxError::BadAddress)?;
            // SAFETY: write preparation above materialized the private frame,
            // and this copy stays within its bounds.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    buf.as_ptr().add(offset),
                    phys_to_virt(frame + page_offset).as_mut_ptr(),
                    len,
                );
            }
            Ok(())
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

        if flags.contains(MappingFlags::WRITE) && self.areas.iter().any(|area|
            area.start() < start + size && area.end() > start && matches!(area.backend(),
                Backend::Lazy { backing: LazyBacking::Shared { may_write: false, .. }, .. }))
        {
            return Err(AxError::PermissionDenied);
        }

        // Break any private COW frames before granting write access.
        if flags.contains(MappingFlags::WRITE) && !self.break_cow_range(start, size) {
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
        self.compressed_read_next = None;
        Ok(())
    }

    /// Release a retired address space's mapping references. The page-table
    /// destructor will free the table pages themselves, including lower levels.
    ///
    /// # Safety
    /// No CPU may use or reactivate this address space after this call.
    /// Stale PTEs deliberately remain until the root table is dropped.
    #[cfg(target_arch = "riscv64")]
    pub unsafe fn retire_inactive(mut self) {
        let areas = core::mem::replace(&mut self.areas, MemorySet::new());
        for area in areas.iter() {
            let backend = area.backend();
            let range = VirtAddrRange { start: area.start(), end: area.end() };
            match backend {
                Backend::Linear { .. } => {}
                Backend::Lazy { backing: LazyBacking::Shared { frames, base, offset, .. }, .. } => {
                    backend.for_each_resident(range, |page| {
                        frames.unmap_page(offset + (page - *base));
                        Ok(())
                    }).expect("invalid shared mapping in retired address space");
                }
                _ => {
                    backend.for_each_resident(range, |page| {
                        match self.pt.query(page) {
                            Ok((frame, _, PageSize::Size4K)) => dealloc_frame(frame),
                            Err(_) if matches!(backend, Backend::Alloc { .. }) => {}
                            _ => return Err(AxError::BadState),
                        }
                        Ok(())
                    }).expect("invalid private mapping in retired address space");
                }
            }
        }
    }

    /// Removes all mappings in the address space.
    pub fn clear(&mut self) {
        self.areas.clear(&mut self.pt).unwrap();
        self.cow_pages.clear();
        self.unlock_all();
        self.compressed_pages.clear();
        self.compressed_read_next = None;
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
            if !arch_access_flags(area.flags()).contains(access_flags) {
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
        self.resolve_page_fault(vaddr, access_flags).unwrap_or(false)
    }

    /// Evict affected resident PTEs while keeping the VMAs and their protections.
    pub fn invalidate_shared_file(&mut self, file: &Arc<SharedPages>, first: usize, last: usize) -> AxResult {
        for area in self.areas.iter() {
            let Backend::Lazy {
                backing: LazyBacking::Shared { frames, base, offset, .. },
                resident,
                ..
            } = area.backend() else {
                continue;
            };
            if !Arc::ptr_eq(frames, file) {
                continue;
            }
            let area_file_offset = offset + (area.start() - *base);
            let skip = first.saturating_sub(area_file_offset).div_ceil(PAGE_SIZE_4K);
            if skip >= area.size() / PAGE_SIZE_4K {
                continue;
            }
            let start = area.start() + skip * PAGE_SIZE_4K;
            let bytes = last.saturating_sub(area_file_offset).min(area.size());
            let end = area.start() + bytes / PAGE_SIZE_4K * PAGE_SIZE_4K;
            if start >= end { continue; }
            let mut pages = resident.lock();
            while let Some(page) = pages.range(start..end).next().copied() {
                self.pt.cursor().unmap(page).map_err(|_| AxError::BadState)?;
                pages.remove(&page);
                frames.unmap_page(offset + (page - *base));
            }
        }
        Ok(())
    }

    /// Resolve a fault, distinguishing inaccessible memory from file mapping SIGBUS.
    pub fn resolve_page_fault(&mut self, vaddr: VirtAddr, access_flags: PageFaultFlags) -> Result<bool, crate::FileBusError> {
        if !self.va_range.contains(vaddr) {
            return Ok(false);
        }
        // 阶段 8: a store into a page that fork() shared copy-on-write is not a
        // real fault -- give this address space its own copy and let the
        // instruction be retried.
        if access_flags.contains(MappingFlags::WRITE)
            && self.cow_pages.contains(&vaddr.align_down_4k().as_usize())
        {
            return Ok(self.handle_cow_fault(vaddr));
        }
        if let Some(area) = self.areas.find(vaddr) {
            let orig_flags = area.flags();
            let access_flags = MappingFlags::from_bits_truncate(access_flags.bits());
            if arch_access_flags(orig_flags).contains(access_flags) {
                let page = vaddr.align_down_4k();
                if self.compressed_pages.get(page).is_some() {
                    return Ok(self.restore_compressed_fault(page, access_flags));
                }
                return area
                    .backend()
                    .handle_page_fault(vaddr, orig_flags, access_flags, &mut self.pt);
            }
        }
        Ok(false)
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
