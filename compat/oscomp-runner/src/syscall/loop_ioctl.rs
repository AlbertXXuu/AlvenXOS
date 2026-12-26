use super::{current_pcb, fd_entry_of, read_user_vec, write_user_bytes};
use crate::{
    drivers::loopdev,
    process::{FdEntry, FdKind, O_PATH},
};
use axerrno::{AxError, AxResult, LinuxError};

const SET_FD: usize = 0x4c00;
const CLR_FD: usize = 0x4c01;
const SET_STATUS: usize = 0x4c02;
const GET_STATUS: usize = 0x4c03;
const SET_STATUS64: usize = 0x4c04;
const GET_STATUS64: usize = 0x4c05;
const SET_CAPACITY: usize = 0x4c07;
const CONFIGURE: usize = 0x4c0a;
const CTL_GET_FREE: usize = 0x4c82;

fn u32_at(data: &[u8], start: usize) -> u32 {
    u32::from_ne_bytes(data[start..start + 4].try_into().unwrap())
}
fn u64_at(data: &[u8], start: usize) -> u64 {
    u64::from_ne_bytes(data[start..start + 8].try_into().unwrap())
}
fn decode(data: &[u8], legacy: bool) -> AxResult<(loopdev::Status, u32)> {
    let (offset, limit, crypt, flags, name) = if legacy {
        let offset = u32_at(data, 20) as i32;
        if offset < 0 {
            return Err(AxError::InvalidInput);
        }
        (offset as u64, 0, 24, 32, 36)
    } else {
        (u64_at(data, 24), u64_at(data, 32), 44, 52, 56)
    };
    let flags = u32_at(data, flags);
    if u32_at(data, crypt) != 0 || flags & !1 != 0 {
        return Err(LinuxError::EOPNOTSUPP.into());
    }
    let mut filename = [0u8; 64];
    filename.copy_from_slice(&data[name..name + 64]);
    Ok((
        loopdev::Status {
            offset,
            limit,
            name: filename,
        },
        flags,
    ))
}
pub(super) fn ioctl(entry: &FdEntry, request: usize, arg: usize) -> AxResult<isize> {
    if entry.flags & O_PATH != 0 {
        return Err(AxError::BadFileDescriptor);
    }
    if let FdKind::Char(node) = &entry.kind {
        if core::ptr::eq(*node, &loopdev::CONTROL) && request == CTL_GET_FREE {
            return loopdev::free();
        }
        return Err(LinuxError::ENOTTY.into());
    }
    let FdKind::Block(node) = entry.kind else {
        return Err(LinuxError::ENOTTY.into());
    };
    if node.major != loopdev::MAJOR {
        return Err(LinuxError::ENOTTY.into());
    }
    let index = node.minor as usize;
    let pcb = current_pcb();
    if matches!(
        request,
        SET_FD | CLR_FD | SET_STATUS | SET_STATUS64 | SET_CAPACITY | CONFIGURE
    ) && !pcb.lock().model.cred.is_root()
    {
        return Err(LinuxError::EPERM.into());
    }
    match request {
        SET_FD => loopdev::attach(
            index,
            fd_entry_of(arg)?,
            entry.flags,
            false,
            Default::default(),
        )?,
        CLR_FD => loopdev::detach(index)?,
        SET_CAPACITY => loopdev::configure(index, None)?,
        CONFIGURE => {
            let data = read_user_vec(&pcb.lock(), arg, 304)?;
            if !matches!(u32_at(&data, 4), 0 | 512) {
                return Err(LinuxError::EOPNOTSUPP.into());
            }
            let (status, flags) = decode(&data[8..240], false)?;
            loopdev::attach(
                index,
                fd_entry_of(u32_at(&data, 0) as usize)?,
                entry.flags,
                flags & 1 != 0,
                status,
            )?;
        }
        SET_STATUS | SET_STATUS64 => {
            let legacy = request == SET_STATUS;
            let data = read_user_vec(&pcb.lock(), arg, if legacy { 160 } else { 232 })?;
            let (status, _) = decode(&data, legacy)?;
            loopdev::configure(index, Some(status))?;
        }
        GET_STATUS | GET_STATUS64 => {
            let (info, dev, ino, ro) = loopdev::status(index)?;
            let mut data = [0u8; 232];
            let length = if request == GET_STATUS {
                let offset = i32::try_from(info.offset).map_err(|_| LinuxError::EOVERFLOW)?;
                data[0..4].copy_from_slice(&node.minor.to_ne_bytes());
                data[4..8].copy_from_slice(&(dev as u32).to_ne_bytes());
                data[8..16].copy_from_slice(&ino.to_ne_bytes());
                data[20..24].copy_from_slice(&offset.to_ne_bytes());
                data[32..36].copy_from_slice(&(ro as u32).to_ne_bytes());
                data[36..100].copy_from_slice(&info.name);
                160
            } else {
                data[..8].copy_from_slice(&dev.to_ne_bytes());
                data[8..16].copy_from_slice(&ino.to_ne_bytes());
                data[24..32].copy_from_slice(&info.offset.to_ne_bytes());
                data[32..40].copy_from_slice(&info.limit.to_ne_bytes());
                data[40..44].copy_from_slice(&node.minor.to_ne_bytes());
                data[52..56].copy_from_slice(&(ro as u32).to_ne_bytes());
                data[56..120].copy_from_slice(&info.name);
                232
            };
            write_user_bytes(&pcb.lock(), arg, &data[..length])?;
        }
        _ => return Err(LinuxError::ENOTTY.into()),
    }
    Ok(0)
}
