//! Release non-PI robust futexes registered by a thread leaving its address space.
use super::{
    AddrSpace, Arc, MappingFlags, Mutex, ProcessControlBlock, VirtAddr, futex_wake,
    prepare_user_buffer,
};
use axerrno::{AxError, AxResult};
use memory_addr::MemoryAddr;
use core::sync::atomic::{AtomicU32, Ordering};

const LIST_LIMIT: usize = 2048;
const WAITERS: u32 = 0x8000_0000;
const OWNER_DIED: u32 = 0x4000_0000;
const TID_MASK: u32 = 0x3fff_ffff;

fn user_pointer(aspace: &Arc<Mutex<AddrSpace>>, address: usize) -> AxResult<usize> {
    let mut value = [0; core::mem::size_of::<usize>()];
    crate::uaccess::check_user_range(address, value.len())?;
    let mut space = aspace.lock();
    let va = VirtAddr::from_usize(address);
    prepare_user_buffer(&mut space, va, value.len(), MappingFlags::READ)?;
    space.read(va, &mut value)?;
    Ok(usize::from_ne_bytes(value))
}

fn owner_died(
    aspace: &Arc<Mutex<AddrSpace>>,
    node: usize,
    offset: isize,
    tid: u32,
    pending: bool,
) -> AxResult {
    // Linux encodes PI in bit 0 of each list link. The runner implements
    // WAIT/WAKE, not the kernel-owned PI mutex or its handoff protocol.
    if node & 1 != 0 {
        return Ok(());
    }
    let addr = node.checked_add_signed(offset).ok_or(AxError::BadAddress)?;
    if addr & 3 != 0 {
        return Err(AxError::InvalidInput);
    }
    crate::uaccess::check_user_range(addr, 4)?;
    let wake = {
        let va = VirtAddr::from_usize(addr);
        let mut space = aspace.lock();
        let writable = MappingFlags::READ | MappingFlags::WRITE | MappingFlags::USER;
        prepare_user_buffer(&mut space, va, 4, writable)?;
        let page = va.align_down_4k();
        if !space.query(page)?.1.contains(writable) && !space.handle_page_fault(va, writable) {
            return Err(AxError::BadAddress);
        }
        let (frame, flags, _) = space.query(page)?;
        if !flags.contains(writable) {
            return Err(AxError::BadAddress);
        }
        // The four-byte word is aligned, within this checked user page. The
        // address-space lock pins the PTE, while CAS synchronizes with user
        // atomics in this address space and in other shared mappings.
        let direct = axhal::mem::phys_to_virt(frame + (addr - page.as_usize()));
        let word = unsafe { &*direct.as_ptr().cast::<AtomicU32>() };
        match word.fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
            (old & TID_MASK == tid).then_some((old & WAITERS) | OWNER_DIED)
        }) {
            Ok(old) => old & WAITERS != 0,
            // Death between unlocking a mutex and waking its waiter.
            Err(0) if pending => true,
            _ => false,
        }
    };
    if wake {
        futex_wake(aspace, addr, 1);
    }
    Ok(())
}

fn walk(aspace: &Arc<Mutex<AddrSpace>>, head: usize, tid: u32) -> AxResult {
    let mut node = user_pointer(aspace, head)?;
    let offset = user_pointer(aspace, head.checked_add(8).ok_or(AxError::BadAddress)?)? as isize;
    let pending = user_pointer(aspace, head.checked_add(16).ok_or(AxError::BadAddress)?)?;
    for _ in 0..LIST_LIMIT {
        let entry = node & !1;
        if entry == head {
            break;
        }
        let next = user_pointer(aspace, entry);
        if entry != (pending & !1) {
            owner_died(aspace, node, offset, tid, false)?;
        }
        node = next?;
    }
    if pending & !1 != 0 {
        owner_died(aspace, pending, offset, tid, true)?;
    }
    Ok(())
}

pub(crate) fn cleanup(pcb: &Arc<Mutex<ProcessControlBlock>>) {
    let (aspace, head, tid) = {
        let mut guard = pcb.lock();
        let head = core::mem::take(&mut guard.robust_list_head);
        if head == 0 {
            return;
        }
        (guard.aspace.clone(), head, guard.pid as u32)
    };
    // The list is user-maintained. A bad pointer ends best-effort cleanup.
    let _ = walk(&aspace, head, tid);
}
