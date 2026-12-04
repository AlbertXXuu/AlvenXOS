//! Address spaces that may have resident shared regular-file pages.
use alloc::{
    collections::BTreeMap,
    sync::{Arc, Weak},
    vec::Vec,
};
use axerrno::{AxError, AxResult};
use axmm::{AddrSpace, SharedPages};
use axstd::sync::Mutex;

type Space = Mutex<AddrSpace>;

struct Registry {
    spaces: BTreeMap<usize, Weak<Space>>,
    generation: usize,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    spaces: BTreeMap::new(),
    generation: 0,
});

impl Registry {
    fn add(&mut self, space: &Arc<Space>) {
        let id = Arc::as_ptr(space) as usize;
        if self.spaces.get(&id).is_some_and(|w| w.strong_count() != 0) {
            return;
        }
        if self.generation % 64 == 0 {
            self.spaces.retain(|_, w| w.strong_count() != 0);
        }
        self.spaces.insert(id, Arc::downgrade(space));
        self.generation = self.generation.wrapping_add(1);
    }
}

pub fn register(space: &Arc<Space>) {
    REGISTRY.lock().add(space);
}

/// Called while the parent's address space is still locked after copying its
/// PTEs. Thus a new child is either in our sweep or inherited an already
/// invalidated parent. The registry lock never nests an address-space lock.
pub fn inherit(parent: &Arc<Space>, child: &Arc<Space>) {
    let mut registry = REGISTRY.lock();
    if registry
        .spaces
        .contains_key(&(Arc::as_ptr(parent) as usize))
    {
        registry.add(child);
    }
}

/// Reject an unsupported shootdown before publishing the smaller file size.
pub fn fence_available() -> bool {
    if axhal::cpu_num() <= 1 {
        return true;
    }
    #[cfg(target_arch = "riscv64")]
    if sbi_rt::probe_extension(sbi_rt::Fence).is_available() {
        return true;
    }
    false
}

pub fn invalidate(backing: &Arc<SharedPages>, size: usize) -> AxResult {
    evict(backing, size, usize::MAX)?;
    backing.finish_invalidation();
    Ok(())
}

/// Evict PTEs for whole pages in a file byte range and fence all active harts.
pub fn evict(backing: &Arc<SharedPages>, start: usize, end: usize) -> AxResult {
    loop {
        let (generation, owners) = {
            let registry = REGISTRY.lock();
            (
                registry.generation,
                registry
                    .spaces
                    .values()
                    .filter_map(Weak::upgrade)
                    .collect::<Vec<_>>(),
            )
        };
        for owner in owners {
            owner.lock().invalidate_shared_file(backing, start, end)?;
        }
        if REGISTRY.lock().generation == generation {
            break;
        }
    }
    // Page-table cursor destruction has fenced local translations. Complete
    // the remote fence as well before allowing detached frames to be reused.
    #[cfg(target_arch = "riscv64")]
    if axhal::cpu_num() > 1
        && !sbi_rt::remote_sfence_vma(
            sbi_rt::HartMask::from_mask_base(0, usize::MAX),
            0,
            usize::MAX,
        )
        .is_ok()
    {
        return Err(AxError::Unsupported);
    }
    Ok(())
}
