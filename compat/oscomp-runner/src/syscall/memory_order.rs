use core::sync::atomic::{fence, Ordering};

use axerrno::{AxError, AxResult, LinuxError};

use super::{current_pcb, linux_err};

const QUERY: i32 = 0;
const GLOBAL: i32 = 1 << 0;
const GLOBAL_EXPEDITED: i32 = 1 << 1;
const REGISTER_GLOBAL_EXPEDITED: i32 = 1 << 2;
const PRIVATE_EXPEDITED: i32 = 1 << 3;
const REGISTER_PRIVATE_EXPEDITED: i32 = 1 << 4;
const GET_REGISTRATIONS: i32 = 1 << 9;
const SUPPORTED: i32 = GLOBAL
    | GLOBAL_EXPEDITED
    | REGISTER_GLOBAL_EXPEDITED
    | PRIVATE_EXPEDITED
    | REGISTER_PRIVATE_EXPEDITED
    | GET_REGISTRATIONS;

pub(super) fn membarrier(command: i32, flags: u32) -> AxResult<isize> {
    if flags != 0 {
        return Err(AxError::InvalidInput);
    }
    // No sibling can run userspace concurrently on one CPU. A multiprocessor
    // implementation also needs ordering on the remote CPUs before returning.
    if axhal::cpu_num() != 1 {
        return match command {
            QUERY => Ok(0),
            _ => Err(AxError::InvalidInput),
        };
    }

    match command {
        QUERY => return Ok(SUPPORTED as isize),
        GLOBAL | GLOBAL_EXPEDITED => {}
        GET_REGISTRATIONS | REGISTER_GLOBAL_EXPEDITED | REGISTER_PRIVATE_EXPEDITED
        | PRIVATE_EXPEDITED => {
            let address_space = current_pcb().lock().aspace.clone();
            let mut address_space = address_space.lock();
            match command {
                GET_REGISTRATIONS => return Ok(address_space.membarrier_registrations() as isize),
                PRIVATE_EXPEDITED => {
                    if address_space.membarrier_registrations()
                        & REGISTER_PRIVATE_EXPEDITED as u32 == 0
                    {
                        return Err(linux_err(LinuxError::EPERM));
                    }
                }
                _ => address_space.register_membarrier(command as u32),
            }
        }
        _ => return Err(AxError::InvalidInput),
    }
    fence(Ordering::SeqCst);
    Ok(0)
}

#[cfg(target_arch = "riscv64")]
pub(super) fn riscv_flush_icache(flags: usize) -> AxResult<isize> {
    const LOCAL: usize = 1;
    if flags & !LOCAL != 0 {
        return Err(AxError::InvalidInput);
    }

    unsafe { core::arch::asm!("fence.i", options(nostack)) };
    if axhal::cpu_num() > 1 {
        // The caller can migrate after a local flush. Synchronize every
        // available hart so it can resume anywhere without stale instructions.
        fence(Ordering::SeqCst);
        let all_harts = sbi_rt::HartMask::from_mask_base(0, usize::MAX);
        let result = sbi_rt::remote_fence_i(all_harts);
        if !result.is_ok() {
            return Err(AxError::Unsupported);
        }
    }
    Ok(0)
}
