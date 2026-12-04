//! 阶段 8: copy-on-write (COW) frame bookkeeping.
//!
//! `fork()` no longer copies the user pages. It maps the parent's physical
//! frames into the child, write-protects both copies, and remembers the pages
//! in `AddrSpace::cow_pages`. The first store to such a page takes a trap and
//! [`crate::AddrSpace::handle_cow_fault`] gives the faulting address space a
//! private copy.
//!
//! Because one frame is now reachable from more than one address space, the
//! frame may only be returned to the global allocator when **every** address
//! space that maps it is gone. This module keeps that reference count:
//!
//! * [`share_frame`] -- one more address space maps the frame (called by fork,
//!   once per shared page);
//! * [`put_frame`] -- one address space dropped the frame (called from the
//!   normal `unmap` path and from a COW break); returns `true` while somebody
//!   else still maps it, i.e. "do **not** free it yet".
//!
//! A frame that was never shared is not in the table at all: `put_frame`
//! returns `false` for it, so `dealloc_frame` frees it as before. That makes
//! the accounting invisible for every non-`fork`ed mapping.

use alloc::collections::BTreeMap;

use kspin::SpinNoIrq;
use memory_addr::PhysAddr;

/// Page-table/backing ownership is separate from kernel pins so a pipe does
/// not turn a private mapping into shared memory in /proc accounting.
struct References {
    owners: usize,
    pins: usize,
}

pub(crate) enum FrameReference {
    Owner,
    Pin,
}

static SHARED_FRAMES: SpinNoIrq<BTreeMap<usize, References>> = SpinNoIrq::new(BTreeMap::new());

pub(crate) fn retain(frame: PhysAddr, reference: FrameReference) {
    let mut frames = SHARED_FRAMES.lock();
    let refs = frames
        .entry(frame.as_usize())
        .or_insert(References { owners: 1, pins: 0 });
    match reference {
        FrameReference::Owner => refs.owners += 1,
        FrameReference::Pin => refs.pins += 1,
    }
}

/// Records one more address space mapping an already owned frame.
pub fn share_frame(frame: PhysAddr) {
    retain(frame, FrameReference::Owner);
}

/// Release the frame only after the last owner and the last pin have left.
pub(crate) fn put_frame(frame: PhysAddr, reference: FrameReference) -> bool {
    let mut frames = SHARED_FRAMES.lock();
    let key = frame.as_usize();
    let Some(refs) = frames.get_mut(&key) else {
        debug_assert!(matches!(reference, FrameReference::Owner));
        return false;
    };
    match reference {
        FrameReference::Owner => refs.owners -= 1,
        FrameReference::Pin => refs.pins -= 1,
    }
    let live = refs.owners != 0 || refs.pins != 0;
    if refs.pins == 0 && refs.owners <= 1 {
        frames.remove(&key);
    }
    live
}

/// Number of owners (1 for an ordinary private page).
pub fn ref_count(frame: PhysAddr) -> usize {
    SHARED_FRAMES
        .lock()
        .get(&frame.as_usize())
        .map_or(1, |r| r.owners)
}

pub(crate) fn is_pinned(frame: PhysAddr) -> bool {
    SHARED_FRAMES
        .lock()
        .get(&frame.as_usize())
        .is_some_and(|r| r.pins != 0)
}
