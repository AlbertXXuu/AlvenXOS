//! Linux RV64 rt_sigframe. Only userspace register state crosses the ABI.
use crate::{
    process::{ProcessControlBlock, SigStackInfo},
    trap::TrapContext,
    uaccess,
};
use axerrno::{AxError, AxResult};
use axhal::paging::MappingFlags;

// siginfo_t is 128 bytes. Within ucontext the 128-byte sigmask follows
// uc_flags, uc_link and stack_t. mcontext is aligned for the FP register union.
const UCONTEXT: usize = 128;
const STACK: usize = UCONTEXT + 16;
const MASK: usize = UCONTEXT + 40;
const GREGS: usize = UCONTEXT + 176;
const FPREGS: usize = GREGS + 32 * 8;
const FRAME_SIZE: usize = FPREGS + 528;

fn put_word(buf: &mut [u8], offset: usize, value: usize) {
    buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn word(buf: &[u8], offset: usize) -> usize {
    usize::from_le_bytes(buf[offset..offset + 8].try_into().unwrap())
}

pub fn install(
    pcb: &ProcessControlBlock,
    cx: &mut TrapContext,
    signum: usize,
    info: crate::cred::SigInfo,
    mask: u64,
    restart: Option<(usize, usize)>,
    action: crate::process::SigAction,
) -> AxResult<()> {
    let stack = *pcb.sig_stack.lock();
    let on_alt = stack.flags & 2 == 0 && cx.x[2].wrapping_sub(stack.base) < stack.size;
    let switch_stack = !on_alt && stack.flags & 2 == 0 && action.flags & 0x08000000 != 0;
    let top = if switch_stack {
        stack
            .base
            .checked_add(stack.size)
            .ok_or(AxError::BadAddress)?
    } else {
        cx.x[2]
    };
    let sp = top.checked_sub(FRAME_SIZE).ok_or(AxError::BadAddress)? & !15;
    if (on_alt || switch_stack) && sp < stack.base {
        return Err(AxError::BadAddress);
    }
    let mut frame = [0u8; FRAME_SIZE];
    frame[0..4].copy_from_slice(&(signum as i32).to_le_bytes());
    frame[8..12].copy_from_slice(&info.code.to_le_bytes());
    frame[16..20].copy_from_slice(&info.pid.to_le_bytes());
    frame[20..24].copy_from_slice(&info.uid.to_le_bytes());
    put_word(&mut frame, 24, info.value);
    put_word(&mut frame, STACK, stack.base);
    let stack_flags = (stack.flags & !1) | u32::from(on_alt);
    frame[STACK + 8..STACK + 12].copy_from_slice(&stack_flags.to_le_bytes());
    put_word(&mut frame, STACK + 16, stack.size);
    put_word(&mut frame, MASK, mask as usize);
    put_word(&mut frame, GREGS, restart.map_or(cx.sepc, |r| r.0));
    for i in 1..32 {
        put_word(&mut frame, GREGS + i * 8, cx.x[i]);
    }
    if let Some((_, a0)) = restart {
        put_word(&mut frame, GREGS + 10 * 8, a0);
    }
    for (i, reg) in cx.fp.iter().enumerate() {
        frame[FPREGS + i * 8..FPREGS + (i + 1) * 8].copy_from_slice(&reg.to_le_bytes());
    }
    frame[FPREGS + 256..FPREGS + 260].copy_from_slice(&(cx.fcsr as u32).to_le_bytes());
    let mut aspace = pcb.aspace.lock();
    if !aspace.can_access_range(
        sp.into(),
        FRAME_SIZE,
        MappingFlags::USER | MappingFlags::WRITE,
    ) {
        return Err(AxError::BadAddress);
    }
    uaccess::copy_to_user(&mut aspace, sp, &frame)?;
    drop(aspace);
    if stack.flags & SigStackInfo::AUTODISARM != 0 {
        *pcb.sig_stack.lock() = SigStackInfo::default();
    } else if switch_stack {
        pcb.sig_stack.lock().flags |= 1;
    }
    cx.x[2] = sp;
    cx.x[10] = signum;
    cx.x[11] = sp;
    cx.x[12] = sp + UCONTEXT;
    cx.x[1] = crate::process::layout::sigtrampoline().as_usize();
    cx.sepc = action.handler;
    Ok(())
}

pub fn restore(pcb: &ProcessControlBlock, cx: &mut TrapContext) -> AxResult<()> {
    let aspace = pcb.aspace.lock();
    if cx.x[2] & 15 != 0
        || !aspace.can_access_range(
            cx.x[2].into(),
            FRAME_SIZE,
            MappingFlags::USER | MappingFlags::READ,
        )
    {
        return Err(AxError::BadAddress);
    }
    let frame = uaccess::copy_from_user(&aspace, cx.x[2], FRAME_SIZE)?;
    let pc = word(&frame, GREGS);
    uaccess::check_user_range(pc, 2)?;
    drop(aspace);
    cx.sepc = pc;
    for i in 1..32 {
        cx.x[i] = word(&frame, GREGS + i * 8);
    }
    for (i, reg) in cx.fp.iter_mut().enumerate() {
        *reg = word(&frame, FPREGS + i * 8) as u64;
    }
    cx.fcsr =
        u32::from_le_bytes(frame[FPREGS + 256..FPREGS + 260].try_into().unwrap()) as usize & 0xff;
    let unmaskable = crate::task::signal_to_bit(crate::task::SIGKILL)
        | crate::task::signal_to_bit(crate::task::SIGSTOP);
    pcb.signal_mask
        .lock()
        .set_bits(word(&frame, MASK) as u64 & !unmaskable);
    let flags = u32::from_le_bytes(frame[STACK + 8..STACK + 12].try_into().unwrap());
    if matches!(flags & !SigStackInfo::AUTODISARM, 0 | 1 | 2) {
        *pcb.sig_stack.lock() = SigStackInfo {
            base: word(&frame, STACK),
            size: word(&frame, STACK + 16),
            flags,
        };
    }
    Ok(())
}
