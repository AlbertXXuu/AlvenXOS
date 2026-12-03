//! Physical pages shared across address spaces.

use alloc::{collections::BTreeMap, vec::Vec};
use axerrno::{AxError, AxResult};
use axhal::mem::phys_to_virt;
use axhal::paging::{MappingFlags, PageSize, PageTable};
use kspin::SpinNoIrq;
use memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};

use super::alloc::{alloc_frame, dealloc_frame};

/// Owns frames independently of the address spaces that map them.
pub struct SharedPages {
    data: SpinNoIrq<PageData>,
}

struct PageData {
    frames: BTreeMap<usize, PhysAddr>,
    initial: Vec<u8>,
}

impl PageData {
    fn copy_initial(&self, offset: usize, output: &mut [u8]) {
        let bytes = self.initial.get(offset..).unwrap_or_default();
        let count = output.len().min(bytes.len());
        output[..count].copy_from_slice(&bytes[..count]);
        output[count..].fill(0);
    }

    // Visit only resident bytes overlapping the half-open file range.
    fn resident(&self, start: usize, end: usize, mut visit: impl FnMut(usize, PhysAddr, usize)) {
        if start >= end { return; }
        let first = start / PAGE_SIZE_4K * PAGE_SIZE_4K;
        for (&page, &frame) in self.frames.range(first..end) {
            let from = start.max(page);
            let to = end.min(page.saturating_add(PAGE_SIZE_4K));
            visit(from, frame + (from - page), to - from);
        }
    }

    fn resize(&mut self, size: usize) -> AxResult {
        let old = self.initial.len();
        if old == size { return Ok(()); }
        if size > old {
            self.initial.try_reserve(size - old).map_err(|_| AxError::NoMemory)?;
        }
        self.initial.resize(size, 0);
        // The last partial page can have been written beyond EOF through a
        // mapping. Never expose those bytes when the file is extended.
        self.resident(size.min(old), old.max(size), |_, frame, len| unsafe {
            core::ptr::write_bytes(phys_to_virt(frame).as_mut_ptr(), 0, len);
        });
        Ok(())
    }
}

impl SharedPages {
    /// Creates an empty, lazy shared backing.
    pub fn new() -> Self {
        Self::from_bytes(Vec::new())
    }

    /// Reserves the supplied file range without installing any user PTEs.
    pub fn from_bytes(initial: Vec<u8>) -> Self {
        Self { data: SpinNoIrq::new(PageData { frames: BTreeMap::new(), initial }) }
    }

    /// Reads the current file contents, including bytes dirtied through any mapping.
    pub fn file_bytes(&self, start: usize, count: usize) -> AxResult<Vec<u8>> {
        let data = self.data.lock();
        let len = count.min(data.initial.len().saturating_sub(start));
        let mut output = Vec::new();
        if len == 0 { return Ok(output); }
        output.try_reserve_exact(len).map_err(|_| AxError::NoMemory)?;
        output.extend_from_slice(&data.initial[start..start + len]);
        data.resident(start, start + len, |from, frame, n| unsafe {
            core::ptr::copy_nonoverlapping(phys_to_virt(frame).as_ptr(), output.as_mut_ptr().add(from - start), n);
        });
        Ok(output)
    }

    /// Writes file bytes and keeps installed user pages immediately coherent.
    pub fn write_file(&self, start: usize, bytes: &[u8]) -> AxResult<usize> {
        let end = start.checked_add(bytes.len()).ok_or(AxError::InvalidInput)?;
        let mut data = self.data.lock();
        if end > data.initial.len() { data.resize(end)?; }
        data.initial[start..end].copy_from_slice(bytes);
        data.resident(start, end, |from, frame, n| unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr().add(from - start), phys_to_virt(frame).as_mut_ptr(), n);
        });
        Ok(data.initial.len())
    }

    /// Updates the length of a mapped regular file.
    pub fn resize_file(&self, size: usize) -> AxResult { self.data.lock().resize(size) }

    pub(super) fn read(&self, offset: usize, output: &mut [u8]) {
        let base = offset / PAGE_SIZE_4K * PAGE_SIZE_4K;
        debug_assert!(output.len() <= PAGE_SIZE_4K - (offset - base));
        let data = self.data.lock();
        if let Some(&frame) = data.frames.get(&base) {
            unsafe {
                core::ptr::copy_nonoverlapping(phys_to_virt(frame + (offset - base)).as_ptr(),
                    output.as_mut_ptr(), output.len());
            }
        } else {
            data.copy_initial(offset, output);
        }
    }

    pub(super) fn map_page(
        &self,
        page: VirtAddr,
        offset: usize,
        flags: MappingFlags,
        pt: &mut PageTable,
    ) -> bool {
        // Key by segment offset, so different virtual addresses can share it.
        // Hold the lock until the frame is installed so first faults converge.
        let mut data = self.data.lock();
        if let Some(&frame) = data.frames.get(&offset) {
            return pt
                .cursor()
                .map(page, frame, PageSize::Size4K, flags)
                .is_ok();
        }
        let Some(frame) = alloc_frame(false) else {
            return false;
        };
        // Fill the private frame before publishing the PTE or the shared key.
        let target = unsafe {
            core::slice::from_raw_parts_mut(phys_to_virt(frame).as_mut_ptr(), PAGE_SIZE_4K)
        };
        data.copy_initial(offset, target);
        if pt.cursor().map(page, frame, PageSize::Size4K, flags).is_err() {
            dealloc_frame(frame);
            return false;
        }
        data.frames.insert(offset, frame);
        true
    }
}

impl Drop for SharedPages {
    fn drop(&mut self) {
        for &frame in self.data.get_mut().frames.values() {
            dealloc_frame(frame);
        }
    }
}
