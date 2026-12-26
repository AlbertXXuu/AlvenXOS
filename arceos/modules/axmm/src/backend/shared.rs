//! Physical pages shared across address spaces.

use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use axerrno::{AxError, AxResult};
use axhal::mem::phys_to_virt;
use axhal::paging::{MappingFlags, PageSize, PageTable};
use kspin::SpinNoIrq;
use memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};

use super::alloc::{alloc_frame, dealloc_frame};

/// A tmpfs mount charges data pages, including pages instantiated by mmap.
pub struct PageQuota {
    state: SpinNoIrq<(usize, usize)>, // maximum pages and allocated pages
}

impl PageQuota {
    pub fn new(limit: usize) -> Self { Self { state: SpinNoIrq::new((limit, 0)) } }

    pub fn capacity(&self) -> (usize, usize) {
        let (limit, used) = *self.state.lock();
        if limit == usize::MAX { (0, 0) } else { (limit, limit - used) }
    }

    pub fn resize<E: From<AxError>>(&self, limit: usize, update_mount: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        let mut state = self.state.lock();
        if limit < state.1 { return Err(AxError::InvalidInput.into()); }
        update_mount()?;
        state.0 = limit;
        Ok(())
    }

    fn reserve(&self) -> AxResult {
        let mut state = self.state.lock();
        if state.1 == state.0 { return Err(AxError::StorageFull); }
        state.1 += 1;
        Ok(())
    }

    fn release(&self) { self.state.lock().1 -= 1; }
}

/// Owns frames independently of the address spaces that map them.
pub struct SharedPages {
    data: SpinNoIrq<PageData>,
}

struct Page {
    frame: PhysAddr,
    quota: Option<Arc<PageQuota>>,
    // Truncating a file must not free a frame still installed in a page table.
    mappings: usize,
    reserved: bool,
}

impl Drop for Page {
    fn drop(&mut self) {
        dealloc_frame(self.frame);
        if let Some(quota) = &self.quota { quota.release(); }
    }
}

struct PageData {
    // Detached frames remain charged until all outstanding TLB fences finish.
    invalidations: usize,
    quota: Option<Arc<PageQuota>>,
    frames: BTreeMap<usize, Page>,
    // The original file image is dense. Extensions only change the logical
    // size; file writes and mapping faults materialize individual 4 KiB pages.
    initial: Vec<u8>,
    file_size: Option<usize>,
}

impl PageData {
    fn copy_initial(&self, offset: usize, output: &mut [u8]) {
        let bytes = self.initial.get(offset..).unwrap_or_default();
        let count = output.len().min(bytes.len());
        output[..count].copy_from_slice(&bytes[..count]);
        output[count..].fill(0);
    }

    fn allocate_page(&self, offset: usize) -> AxResult<Page> {
        if let Some(quota) = &self.quota { quota.reserve()?; }
        let Some(frame) = alloc_frame(false) else {
            if let Some(quota) = &self.quota { quota.release(); }
            return Err(AxError::NoMemory);
        };
        let target = unsafe {
            core::slice::from_raw_parts_mut(phys_to_virt(frame).as_mut_ptr(), PAGE_SIZE_4K)
        };
        self.copy_initial(offset, target);
        Ok(Page { frame, mappings: 0, reserved: false, quota: self.quota.clone() })
    }

    fn resident(&self, start: usize, end: usize, mut visit: impl FnMut(usize, PhysAddr, usize)) {
        if start >= end {
            return;
        }
        let first = start / PAGE_SIZE_4K * PAGE_SIZE_4K;
        for (&offset, page) in self.frames.range(first..end) {
            let from = start.max(offset);
            let to = end.min(offset.saturating_add(PAGE_SIZE_4K));
            visit(from, page.frame + (from - offset), to - from);
        }
    }

    fn file_read_len(&self, start: usize, count: usize) -> usize {
        count.min(
            self.file_size
                .expect("regular file backing")
                .saturating_sub(start),
        )
    }

    fn copy_resident_file_bytes(&self, start: usize, output: &mut [u8]) {
        self.resident(start, start + output.len(), |from, frame, n| unsafe {
            core::ptr::copy_nonoverlapping(
                phys_to_virt(frame).as_ptr(),
                output.as_mut_ptr().add(from - start),
                n,
            );
        });
    }

    fn resize(&mut self, size: usize) {
        let old = self.file_size.expect("regular file backing");
        if size < old {
            for (_, page) in self.frames.range_mut(size..) {
                page.reserved = false;
            }
            self.initial.truncate(size);
            if self.initial.len() <= self.initial.capacity() / 2 {
                self.initial.shrink_to_fit();
            }
            if self.invalidations == 0 {
                self.frames.retain(|&offset, page| offset < size || page.mappings != 0);
            }
        }
        // Include bytes beyond the previous EOF in its final page. A shared
        // mapping can write there, but extending a file exposes zero bytes.
        self.resident(size.min(old), size.max(old), |_, frame, len| unsafe {
            core::ptr::write_bytes(phys_to_virt(frame).as_mut_ptr(), 0, len);
        });
        self.file_size = Some(size);
    }

    fn prepare_write(&mut self, start: usize, end: usize) -> AxResult<usize> {
        let first = start.max(self.initial.len());
        if first >= end {
            return Ok(end);
        }
        // Publish only the prefix for which backing storage was available.
        let mut new_pages = Vec::new();
        for offset in (first / PAGE_SIZE_4K * PAGE_SIZE_4K..end).step_by(PAGE_SIZE_4K) {
            if !self.frames.contains_key(&offset) {
                new_pages.try_reserve(1).map_err(|_| AxError::NoMemory)?;
                match self.allocate_page(offset) {
                    Ok(page) => new_pages.push((offset, page)),
                    Err(_) if offset > start => {
                        self.frames.extend(new_pages);
                        return Ok(offset);
                    }
                    Err(err) => return Err(err),
                }
            }
        }
        self.frames.extend(new_pages);
        Ok(end)
    }
}

impl SharedPages {
    /// Creates an empty shared anonymous mapping or System V segment.
    pub fn new() -> Self {
        Self {
            data: SpinNoIrq::new(PageData {
                invalidations: 0,
                quota: None,
                frames: BTreeMap::new(),
                initial: Vec::new(),
                file_size: None,
            }),
        }
    }

    /// Retains the original file image without installing any user PTEs.
    pub fn from_bytes(initial: Vec<u8>) -> Self {
        Self {
            data: SpinNoIrq::new(PageData {
                invalidations: 0,
                quota: None,
                frames: BTreeMap::new(),
                file_size: Some(initial.len()),
                initial,
            }),
        }
    }

    pub fn with_quota(quota: Arc<PageQuota>) -> Self {
        Self { data: SpinNoIrq::new(PageData {
            invalidations: 0,
            quota: Some(quota), frames: BTreeMap::new(), initial: Vec::new(), file_size: Some(0),
        }) }
    }

    /// Whether a page's data is already resident in this shared backing.
    pub(crate) fn resident_at(&self, offset: usize) -> bool {
        let data = self.data.lock();
        !data.file_size.is_some_and(|size| offset >= size)
            && (offset < data.initial.len() || data.frames.contains_key(&offset))
    }

    /// Number of physical pages currently held by this backing.
    pub fn resident_pages(&self) -> usize {
        self.data.lock().frames.len()
    }

    /// Counts allocated file blocks in 512-byte units for stat(2).
    pub fn file_blocks(&self) -> u64 {
        let data = self.data.lock();
        let size = data.file_size.expect("regular file backing");
        let dense = data.initial.len().div_ceil(PAGE_SIZE_4K);
        let extra = if data.initial.len() == size {
            0
        } else {
            // Exclude cached pages from the original image and any truncated
            // frames that are still pinned by a user mapping.
            let prefix = dense.saturating_mul(PAGE_SIZE_4K);
            if prefix >= size {
                0
            } else {
                data.frames.len()
                    - data.frames.range(..prefix).count()
                    - data.frames.range(size..).count()
            }
        };
        let reserved = data.frames.range(size..).filter(|(_, page)| page.reserved).count();
        (dense + extra + reserved) as u64 * (PAGE_SIZE_4K / 512) as u64
    }

    /// Reads the current file contents, including bytes dirtied through any mapping.
    pub fn file_bytes(&self, start: usize, count: usize) -> AxResult<Vec<u8>> {
        let data = self.data.lock();
        let len = data.file_read_len(start, count);
        let mut output = Vec::new();
        output
            .try_reserve_exact(len)
            .map_err(|_| AxError::NoMemory)?;
        let original = data.initial.get(start..).unwrap_or_default();
        output.extend_from_slice(&original[..len.min(original.len())]);
        output.resize(len, 0);
        data.copy_resident_file_bytes(start, &mut output);
        Ok(output)
    }

    /// Reads into a kernel buffer without allocating. The page lock is released
    /// before the caller can fault on a user mapping of the same file.
    pub fn read_file_into(&self, start: usize, output: &mut [u8]) -> usize {
        let data = self.data.lock();
        let len = data.file_read_len(start, output.len());
        let output = &mut output[..len];
        data.copy_initial(start, output);
        data.copy_resident_file_bytes(start, output);
        len
    }

    /// Reserves real page backing atomically. An error drops the uncommitted
    /// frames and returns their quota without changing the file length.
    pub fn preallocate_file(&self, start: usize, end: usize, keep_size: bool) -> AxResult<usize> {
        let mut data = self.data.lock();
        let old_size = data.file_size.expect("regular file backing");
        let first = start.max(data.initial.len()) / PAGE_SIZE_4K * PAGE_SIZE_4K;
        let dense_end = data.initial.len().div_ceil(PAGE_SIZE_4K) * PAGE_SIZE_4K;
        let mut staged = Vec::new();
        for offset in (first.max(dense_end)..end).step_by(PAGE_SIZE_4K) {
            if data.frames.contains_key(&offset) { continue; }
            staged.try_reserve(1).map_err(|_| AxError::NoMemory)?;
            staged.push((offset, data.allocate_page(offset)?));
        }
        data.frames.extend(staged);
        let size = if keep_size { old_size } else { end.max(old_size) };
        if size > old_size {
            data.resize(size);
        }
        if end > size {
            for (_, page) in data.frames.range_mut(size..end) {
                page.reserved = true;
            }
        }
        Ok(size)
    }

    /// Punch an empty-initial-image shmem object after evicting full pages.
    /// Any mapping fault that raced the sweep retains its frame and sees the
    /// same zeroed bytes. Unmapped full pages immediately release their quota.
    pub fn punch_shmem(&self, start: usize, end: usize) {
        let mut data = self.data.lock();
        debug_assert!(data.initial.is_empty());
        data.resident(start, end, |_, frame, len| unsafe {
            core::ptr::write_bytes(phys_to_virt(frame).as_mut_ptr(), 0, len);
        });
        let invalidating = data.invalidations != 0;
        data.frames.retain(|&offset, page| {
            if offset < start || end.saturating_sub(offset) < PAGE_SIZE_4K { return true; }
            page.reserved = false;
            invalidating || page.mappings != 0
        });
    }

    /// Writes file bytes and keeps installed user pages immediately coherent.
    pub fn write_file(&self, start: usize, bytes: &[u8]) -> AxResult<(usize, usize)> {
        let mut data = self.data.lock();
        let size = data.file_size.expect("regular file backing");
        if bytes.is_empty() {
            return Ok((0, size));
        }
        let end = start
            .checked_add(bytes.len())
            .ok_or(AxError::InvalidInput)?;
        let end = data.prepare_write(start, end)?;
        if end > size {
            data.resize(end);
        }
        let dense_end = end.min(data.initial.len());
        if start < dense_end {
            data.initial[start..dense_end].copy_from_slice(&bytes[..dense_end - start]);
        }
        data.resident(start, end, |from, frame, n| unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr().add(from - start),
                phys_to_virt(frame).as_mut_ptr(),
                n,
            );
        });
        Ok((end - start, end.max(size)))
    }

    /// Changes the logical file length and discards storage beyond the new end.
    /// Returns true if the caller must revoke stale PTEs before releasing their frames.
    pub fn resize_file(&self, size: usize, fence_available: impl FnOnce() -> bool) -> AxResult<bool> {
        let mut data = self.data.lock();
        let shrank = data.file_size.is_some_and(|old| size < old);
        let pending = shrank && data.frames.range(size..).any(|(_, page)| page.mappings != 0);
        if pending && !fence_available() {
            return Err(AxError::Unsupported);
        }
        data.resize(size);
        if pending {
            data.invalidations += 1;
        }
        Ok(pending)
    }

    /// The caller has invalidated PTEs and fenced stale hardware translations.
    pub fn finish_invalidation(&self) {
        let mut data = self.data.lock();
        data.invalidations -= 1;
        if data.invalidations == 0 {
            let size = data.file_size.unwrap();
            data.frames.retain(|&offset, p| offset < size || p.mappings != 0 || p.reserved);
        }
    }

    pub(super) fn read(&self, offset: usize, output: &mut [u8]) -> bool {
        let base = offset / PAGE_SIZE_4K * PAGE_SIZE_4K;
        debug_assert!(output.len() <= PAGE_SIZE_4K - (offset - base));
        let data = self.data.lock();
        if data.file_size.is_some_and(|len| base >= len) {
            return false;
        }
        if let Some(page) = data.frames.get(&base) {
            unsafe {
                core::ptr::copy_nonoverlapping(
                    phys_to_virt(page.frame + (offset - base)).as_ptr(),
                    output.as_mut_ptr(),
                    output.len(),
                );
            }
        } else {
            data.copy_initial(offset, output);
        }
        true
    }

    pub(super) fn map_page(
        &self,
        page: VirtAddr,
        offset: usize,
        flags: MappingFlags,
        pt: &mut PageTable,
    ) -> Result<bool, super::FileBusError> {
        let mut data = self.data.lock();
        if data.file_size.is_some_and(|size| offset >= size) {
            return Err(super::FileBusError);
        }
        if let Some(stored) = data.frames.get_mut(&offset) {
            if pt
                .cursor()
                .map(page, stored.frame, PageSize::Size4K, flags)
                .is_err()
            {
                return Ok(false);
            }
            stored.mappings += 1;
            return Ok(true);
        }
        let mut stored = match data.allocate_page(offset) {
            Ok(stored) => stored,
            Err(AxError::StorageFull) => return Err(super::FileBusError),
            Err(_) => return Ok(false),
        };
        if pt
            .cursor()
            .map(page, stored.frame, PageSize::Size4K, flags)
            .is_err()
        {
            return Ok(false);
        }
        stored.mappings = 1;
        data.frames.insert(offset, stored);
        Ok(true)
    }

    pub(super) fn inherit_page(&self, offset: usize) {
        self.data
            .lock()
            .frames
            .get_mut(&offset)
            .expect("shared PTE backing")
            .mappings += 1;
    }

    pub(crate) fn unmap_page(&self, offset: usize) {
        let mut data = self.data.lock();
        let beyond_eof = data.invalidations == 0 && data.file_size.is_some_and(|size| offset >= size);
        let page = data.frames.get_mut(&offset).expect("shared PTE backing");
        page.mappings -= 1;
        if beyond_eof && page.mappings == 0 && !page.reserved {
            data.frames.remove(&offset);
        }
    }
}
