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

/// How many address spaces currently map each shared physical frame.
///
/// Keyed by physical address; entries only exist for frames that went through
/// [`share_frame`], so ordinary (private) frames do not cost a lookup entry.
static SHARED_FRAMES: SpinNoIrq<BTreeMap<usize, usize>> = SpinNoIrq::new(BTreeMap::new());

/// Records that one more address space maps `frame`.
///
/// The first sharer is the address space that allocated the frame (it did not
/// register itself, it simply owns it), so the count starts at 1 and becomes 2
/// on the first share.
pub fn share_frame(frame: PhysAddr) {
    let mut frames = SHARED_FRAMES.lock();
    let count = frames.entry(frame.as_usize()).or_insert(1);
    *count += 1;
    if *count == 2 {
        debug!("cow: frame {:#x} is now shared", frame.as_usize());
    }
}

/// Drops one reference to `frame`.
///
/// Returns `true` if the frame is still mapped by another address space (so the
/// caller must **not** free it), `false` if it reached zero references or if it
/// was never shared (the caller frees it).
pub(crate) fn put_frame(frame: PhysAddr) -> bool {
    let key = frame.as_usize();
    let mut frames = SHARED_FRAMES.lock();
    match frames.get_mut(&key) {
        Some(count) => {
            *count -= 1;
            if *count == 0 {
                frames.remove(&key);
                false
            } else {
                true
            }
        }
        None => false,
    }
}

/// Number of address spaces mapping `frame` (1 for a private frame).
pub fn ref_count(frame: PhysAddr) -> usize {
    SHARED_FRAMES
        .lock()
        .get(&frame.as_usize())
        .copied()
        .unwrap_or(1)
}
