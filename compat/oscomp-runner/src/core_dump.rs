//! ELF64 postmortem images for ordinary user processes.
use crate::{cred, memfs, process, task, trap::TrapContext};
use alloc::{sync::Arc, vec::Vec};
use axerrno::{AxError, AxResult};
use axhal::paging::MappingFlags;
use axstd::sync::Mutex;
use core::sync::atomic::Ordering;
use memory_addr::{PAGE_SIZE_4K, VirtAddr};

const ELF_HEADER: usize = 64;
const PROGRAM_HEADER: usize = 56;
#[cfg(target_arch = "riscv64")]
const MACHINE: u16 = 243;
#[cfg(target_arch = "loongarch64")]
const MACHINE: u16 = 258;
#[cfg(target_arch = "riscv64")]
const GREG_COUNT: usize = 32;
#[cfg(target_arch = "loongarch64")]
const GREG_COUNT: usize = 45;
const FPVALID: usize = 112 + GREG_COUNT * 8;
const PRSTATUS: usize = FPVALID + 8; // int pr_fpvalid and alignment padding
#[cfg(target_arch = "riscv64")]
const FPREGSET: usize = 264;
#[cfg(target_arch = "loongarch64")]
const FPREGSET: usize = 272;
const NOTE_PREFIX: usize = 20; // namesz/descsz/type, "CORE\0", four-byte alignment
const NOTES: usize = 2 * NOTE_PREFIX + PRSTATUS + FPREGSET;

fn put16(out: &mut [u8], at: usize, value: u16) {
    out[at..at + 2].copy_from_slice(&value.to_le_bytes());
}
fn put32(out: &mut [u8], at: usize, value: u32) {
    out[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
fn put64(out: &mut [u8], at: usize, value: u64) {
    out[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

struct Identity {
    tid: usize,
    parent: usize,
    group: usize,
    session: usize,
    pending: u64,
    blocked: u64,
}

fn note(out: &mut [u8], kind: u32, size: usize) -> &mut [u8] {
    put32(out, 0, 5);
    put32(out, 4, size as u32);
    put32(out, 8, kind);
    out[12..17].copy_from_slice(b"CORE\0");
    &mut out[NOTE_PREFIX..NOTE_PREFIX + size]
}

fn image(
    space: &axmm::AddrSpace,
    cx: &TrapContext,
    id: &Identity,
    sig: usize,
    limit: usize,
) -> AxResult<Vec<u8>> {
    if limit < PAGE_SIZE_4K {
        return Err(axerrno::LinuxError::EFBIG.into());
    }
    let mut ranges = space.core_ranges()?;
    // Preserve the faulting stack and instruction page when the soft limit
    // only permits a subset. Program headers are emitted in address order.
    let sp = VirtAddr::from_usize(cx.x[2]);
    let pc = VirtAddr::from_usize(cx.sepc);
    ranges.sort_unstable_by_key(|&(start, len, _)| {
        let span = start..start + len;
        if span.contains(&sp) {
            0
        } else if span.contains(&pc) {
            1
        } else {
            2
        }
    });
    let max_loads = ((limit - ELF_HEADER - PROGRAM_HEADER - NOTES) / PROGRAM_HEADER).min(65533);
    ranges.truncate(max_loads);
    let notes_start = ELF_HEADER + PROGRAM_HEADER * (1 + ranges.len());
    let notes_end = notes_start + NOTES;
    let mut size = notes_end.next_multiple_of(PAGE_SIZE_4K);
    let mut loads = Vec::new();
    loads
        .try_reserve_exact(ranges.len())
        .map_err(|_| AxError::NoMemory)?;
    for (start, mem_len, flags) in ranges {
        let len = mem_len.min(limit.saturating_sub(size));
        loads.push((start, mem_len, size, len, flags));
        size = size.checked_add(len).ok_or(AxError::NoMemory)?;
    }
    loads.sort_unstable_by_key(|row| row.0);
    // A limit smaller than the next alignment boundary still holds all notes.
    let file_size = loads
        .iter()
        .filter(|row| row.3 != 0)
        .map(|row| row.2 + row.3)
        .max()
        .unwrap_or(notes_end);
    let mut out = Vec::new();
    out.try_reserve_exact(file_size)
        .map_err(|_| AxError::NoMemory)?;
    out.resize(file_size, 0);
    out[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    put16(&mut out, 16, 4);
    put16(&mut out, 18, MACHINE);
    // Linux v6.12 binfmt_elf uses ELF_CORE_EFLAGS (0), not the executable ABI flags.
    put32(&mut out, 48, 0);
    put32(&mut out, 20, 1);
    put64(&mut out, 32, ELF_HEADER as u64);
    put16(&mut out, 52, ELF_HEADER as u16);
    put16(&mut out, 54, PROGRAM_HEADER as u16);
    put16(&mut out, 56, (loads.len() + 1) as u16);
    put32(&mut out, ELF_HEADER, 4);
    put64(&mut out, ELF_HEADER + 8, notes_start as u64);
    put64(&mut out, ELF_HEADER + 32, NOTES as u64);
    put64(&mut out, ELF_HEADER + 48, 4);
    let status = note(&mut out[notes_start..], 1, PRSTATUS);
    put32(status, 0, sig as u32);
    put16(status, 12, sig as u16);
    put64(status, 16, id.pending);
    put64(status, 24, id.blocked);
    for (i, v) in [id.tid, id.parent, id.group, id.session]
        .into_iter()
        .enumerate()
    {
        put32(status, 32 + 4 * i, v as u32);
    }
    #[cfg(target_arch = "riscv64")]
    {
        put64(status, 112, cx.sepc as u64);
        for i in 1..32 {
            put64(status, 112 + i * 8, cx.x[i] as u64);
        }
    }
    #[cfg(target_arch = "loongarch64")]
    {
        // Invert trap_la64/trap.S SAVE_GPRS plus the separate sp/t0 saves.
        // r0 and the ten reserved slots stay zero. Never copy kernel frame fields.
        const SLOT: [usize; 32] = [
            0, 1, 4, 2, 10, 11, 12, 13, 14, 15, 16, 17, 3, 5, 6, 7,
            8, 9, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31,
        ];
        for (reg, &slot) in SLOT.iter().enumerate().skip(1) {
            put64(status, 112 + reg * 8, cx.x[slot] as u64);
        }
        let trap = task::core_trap();
        put64(status, 112 + 32 * 8, trap.orig_a0 as u64);
        put64(status, 112 + 33 * 8, cx.sepc as u64);
        put64(status, 112 + 34 * 8, trap.badv as u64);
    }
    put32(status, FPVALID, 1);
    let fp = note(
        &mut out[notes_start + NOTE_PREFIX + PRSTATUS..],
        2,
        FPREGSET,
    );
    for i in 0..32 {
        put64(fp, i * 8, cx.fp[i]);
    }
    #[cfg(target_arch = "riscv64")]
    put32(fp, 256, cx.fcsr as u32);
    #[cfg(target_arch = "loongarch64")]
    {
        // Linux SAVE_FCC stores one condition bit in each byte, FCC0 first.
        for bit in 0..8 {
            fp[256 + bit] = ((cx.fcsr >> (32 + bit)) & 1) as u8;
        }
        put32(fp, 264, cx.fcsr as u32);
    }
    for (i, (start, mem_len, offset, len, flags)) in loads.into_iter().enumerate() {
        let ph = ELF_HEADER + (i + 1) * PROGRAM_HEADER;
        let mode = u32::from(flags.contains(MappingFlags::EXECUTE))
            | (u32::from(flags.contains(MappingFlags::WRITE)) << 1)
            | 4;
        put32(&mut out, ph, 1);
        put32(&mut out, ph + 4, mode);
        put64(&mut out, ph + 8, if len == 0 { 0 } else { offset as u64 });
        put64(&mut out, ph + 16, start.as_usize() as u64);
        put64(&mut out, ph + 32, len as u64);
        put64(&mut out, ph + 40, mem_len as u64);
        put64(&mut out, ph + 48, PAGE_SIZE_4K as u64);
        if len > 0 {
            space.read(start, &mut out[offset..offset + len])?;
        }
    }
    Ok(out)
}

fn dump(pcb: &Arc<Mutex<process::ProcessControlBlock>>, sig: usize) -> AxResult {
    let cx = task::current_trap_cx();
    let (space, context, cred, id, limit) = {
        let task = pcb.lock();
        let cred = &task.model.cred;
        if !task.model.dumpable.load(Ordering::Acquire)
            || cred.uid != cred.euid
            || cred.gid != cred.egid
            || cred.fsuid != cred.euid
            || cred.fsgid != cred.egid
        {
            return Err(AxError::PermissionDenied);
        }
        let limits = task.model.rlimits.lock();
        let limit = limits
            .get(cred::RLIMIT_CORE)
            .ok_or(AxError::InvalidInput)?
            .cur
            .min(
                limits
                    .get(cred::RLIMIT_FSIZE)
                    .ok_or(AxError::InvalidInput)?
                    .cur,
            );
        if limit < PAGE_SIZE_4K as u64 {
            return Err(axerrno::LinuxError::EFBIG.into());
        }
        let group = task.thread_group.lock();
        let id = Identity {
            tid: task.pid,
            parent: task.ppid,
            group: group.pgid,
            session: group.sid,
            pending: task.pending_signals.lock().bits(),
            blocked: task.signal_mask.lock().bits(),
        };
        (
            task.aspace.clone(),
            task.fs_context.lock().clone(),
            cred.clone(),
            id,
            limit as usize,
        )
    };
    let path = memfs::resolve_from(&context.root.resolved()?, &context.cwd.resolved()?, "core", false, |fs, path| {
        let m = fs.metadata(path).ok_or(AxError::NotFound)?;
        if !m.is_dir || !m.allows(&cred, 1) {
            return Err(AxError::PermissionDenied);
        }
        Ok(())
    })?;
    let bytes = image(&space.lock(), cx, &id, sig, limit)?;
    path.file_system.write_core(&path, &cred, bytes)
}

pub fn fatal_exit(pcb: &Arc<Mutex<process::ProcessControlBlock>>, sig: usize) {
    use crate::task::{
        SIGABRT, SIGBUS, SIGFPE, SIGILL, SIGQUIT, SIGSEGV, SIGSYS, SIGTRAP, SIGXCPU, SIGXFSZ,
    };
    if !matches!(
        sig,
        SIGABRT
            | SIGBUS
            | SIGFPE
            | SIGILL
            | SIGQUIT
            | SIGSEGV
            | SIGSYS
            | SIGTRAP
            | SIGXCPU
            | SIGXFSZ
    ) {
        return;
    }
    let (tgid, group) = {
        let p = pcb.lock();
        (p.tgid, p.thread_group.clone())
    };
    {
        let mut g = group.lock();
        if g.fatal_status != 0 || g.exit_requested().is_some() {
            return;
        }
        g.fatal_status = sig as u8;
    }
    // Stop siblings at their kernel safe points before obtaining the address
    // space lock. wait cannot collect the leader while this thread is still live.
    process::request_group_exit(tgid, 128 + sig as i32);
    if dump(pcb, sig).is_ok() {
        group.lock().fatal_status |= 0x80;
    }
}
