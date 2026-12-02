//! Physical pages shared across address spaces.

use alloc::collections::BTreeMap;
use axhal::paging::{MappingFlags, PageSize, PageTable};
use kspin::SpinNoIrq;
use memory_addr::{PhysAddr, VirtAddr};

use super::alloc::{dealloc_frame, map_zeroed_page};

/// Owns frames independently of the address spaces that map them.
pub struct SharedPages {
    frames: SpinNoIrq<BTreeMap<usize, PhysAddr>>,
}

impl SharedPages {
    /// Creates an empty, lazy shared backing.
    pub fn new() -> Self {
        Self {
            frames: SpinNoIrq::new(BTreeMap::new()),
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
        let Some(frame) = map_zeroed_page(page, flags, pt) else {
            return false;
        };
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
