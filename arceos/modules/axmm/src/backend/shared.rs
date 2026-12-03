//! Physical pages shared across address spaces.

use alloc::{collections::BTreeMap, vec::Vec};
use axhal::mem::phys_to_virt;
use axhal::paging::{MappingFlags, PageSize, PageTable};
use kspin::SpinNoIrq;
use memory_addr::{PAGE_SIZE_4K, PhysAddr, VirtAddr};

use super::alloc::{alloc_frame, dealloc_frame};

/// Owns frames independently of the address spaces that map them.
pub struct SharedPages {
    frames: SpinNoIrq<BTreeMap<usize, PhysAddr>>,
    initial: Vec<u8>,
}

impl SharedPages {
    /// Creates an empty, lazy shared backing.
    pub fn new() -> Self {
        Self::from_bytes(Vec::new())
    }

    /// Reserves the supplied file range without installing any user PTEs.
    pub fn from_bytes(initial: Vec<u8>) -> Self {
        Self { frames: SpinNoIrq::new(BTreeMap::new()), initial }
    }

    fn copy_initial(&self, offset: usize, output: &mut [u8]) {
        let bytes = self.initial.get(offset..).unwrap_or_default();
        let count = output.len().min(bytes.len());
        output[..count].copy_from_slice(&bytes[..count]);
        output[count..].fill(0);
    }

    pub(super) fn read(&self, offset: usize, output: &mut [u8]) {
        let base = offset / PAGE_SIZE_4K * PAGE_SIZE_4K;
        debug_assert!(output.len() <= PAGE_SIZE_4K - (offset - base));
        let frames = self.frames.lock();
        if let Some(&frame) = frames.get(&base) {
            // The shared backing pins this frame, including after another
            // address space touched it first.
            unsafe {
                core::ptr::copy_nonoverlapping(phys_to_virt(frame + (offset - base)).as_ptr(),
                    output.as_mut_ptr(), output.len());
            }
        } else {
            self.copy_initial(offset, output);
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
        let mut frames = self.frames.lock();
        if let Some(&frame) = frames.get(&offset) {
            return pt
                .cursor()
                .map(page, frame, PageSize::Size4K, flags)
                .is_ok();
        }
        let Some(frame) = alloc_frame(false) else {
            return false;
        };
        // Fill the private frame before publishing the PTE or the shared key.
        let data = unsafe {
            core::slice::from_raw_parts_mut(phys_to_virt(frame).as_mut_ptr(), PAGE_SIZE_4K)
        };
        self.copy_initial(offset, data);
        if pt.cursor().map(page, frame, PageSize::Size4K, flags).is_err() {
            dealloc_frame(frame);
            return false;
        }
        frames.insert(offset, frame);
        true
    }
}

impl Drop for SharedPages {
    fn drop(&mut self) {
        for &frame in self.frames.get_mut().values() {
            dealloc_frame(frame);
        }
    }
}
