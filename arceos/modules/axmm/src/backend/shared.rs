//! Backing storage for one anonymous shared mapping.

use alloc::collections::BTreeMap;
use axhal::paging::{MappingFlags, PageSize, PageTable};
use kspin::SpinNoIrq;
use memory_addr::{PhysAddr, VirtAddr};

use super::alloc::{dealloc_frame, map_zeroed_page};

/// Owns frames independently of the address spaces that map them.
pub struct SharedPages {
    frames: SpinNoIrq<BTreeMap<VirtAddr, PhysAddr>>,
}

impl SharedPages {
    pub(super) fn new() -> Self {
        Self { frames: SpinNoIrq::new(BTreeMap::new()) }
    }

    pub(super) fn map_page(
        &self,
        page: VirtAddr,
        flags: MappingFlags,
        pt: &mut PageTable,
    ) -> bool {
        // Fork preserves virtual addresses. Hold the lock until the frame is
        // installed so concurrent first faults converge on the same frame.
        let mut frames = self.frames.lock();
        if let Some(&frame) = frames.get(&page) {
            return pt.cursor().map(page, frame, PageSize::Size4K, flags).is_ok();
        }
        let Some(frame) = map_zeroed_page(page, flags, pt) else {
            return false;
        };
        frames.insert(page, frame);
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
