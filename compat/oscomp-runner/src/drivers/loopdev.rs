//! Regular-file backed block devices. The backing open file description stays
//! pinned across close/unlink; the immutable VirtIO root is never exposed writable.
use super::blockdev::{BlockNode, DiskRegion};
use super::chardev::{CharDevice, CharNode};
use crate::process::{FdEntry, FdKind, O_PATH, O_RDWR, O_WRONLY};
use alloc::sync::Arc;
use axerrno::{AxError, AxResult, LinuxError};
use axstd::sync::Mutex;

pub const MAJOR: u32 = 7;
const LOOPS: usize = 8;
macro_rules! node {
    ($n:literal) => {
        BlockNode {
            major: MAJOR,
            minor: $n,
            name: concat!("loop", stringify!($n)),
            path: concat!("/dev/loop", stringify!($n)),
        }
    };
}
pub static NODES: [BlockNode; LOOPS] = [
    node!(0),
    node!(1),
    node!(2),
    node!(3),
    node!(4),
    node!(5),
    node!(6),
    node!(7),
];
struct Control;
impl CharDevice for Control {
    fn name(&self) -> &'static str {
        "loop-control"
    }
    fn read(&self, _: &mut [u8]) -> AxResult<usize> {
        Err(AxError::InvalidInput)
    }
    fn write(&self, _: &[u8]) -> AxResult<usize> {
        Err(AxError::InvalidInput)
    }
}
pub static CONTROL: CharNode = CharNode {
    name: "loop-control",
    path: "/dev/loop-control",
    major: 10,
    minor: 237,
    driver: &Control,
};

#[derive(Clone)]
pub struct Status {
    pub offset: u64,
    pub limit: u64,
    pub name: [u8; 64],
}
impl Default for Status {
    fn default() -> Self {
        Self {
            offset: 0,
            limit: 0,
            name: [0; 64],
        }
    }
}
struct Attached {
    disk: Arc<DiskRegion>,
    backing: Arc<FdEntry>,
    readonly: bool,
    status: Status,
}
static ATTACHED: Mutex<[Option<Attached>; LOOPS]> = Mutex::new([const { None }; LOOPS]);

pub fn free() -> AxResult<isize> {
    ATTACHED
        .lock()
        .iter()
        .position(Option::is_none)
        .map(|n| n as isize)
        .ok_or(LinuxError::ENOSPC.into())
}
pub fn device(n: usize) -> Option<Arc<DiskRegion>> {
    ATTACHED.lock()[n].as_ref().map(|entry| entry.disk.clone())
}
fn region(
    n: usize,
    backing: &Arc<FdEntry>,
    readonly: bool,
    status: &Status,
) -> AxResult<Arc<DiskRegion>> {
    let size = backing
        .file
        .as_ref()
        .ok_or(AxError::InvalidInput)?
        .metadata()
        .size;
    let available = size.saturating_sub(status.offset);
    let capacity = if status.limit == 0 {
        available
    } else {
        available.min(status.limit)
    };
    Ok(DiskRegion::file(
        NODES[n].path,
        backing.clone(),
        status.offset,
        capacity & !511,
        !readonly,
    ))
}
pub fn attach(
    n: usize,
    backing: FdEntry,
    device_flags: u32,
    force_ro: bool,
    status: Status,
) -> AxResult {
    if !matches!(backing.kind, FdKind::File) || backing.file.is_none() {
        return Err(AxError::InvalidInput);
    }
    if backing.flags & (O_PATH | O_WRONLY) != 0 {
        return Err(AxError::BadFileDescriptor);
    }
    let readonly =
        force_ro || backing.flags & O_RDWR == 0 || device_flags & (O_RDWR | O_WRONLY) == 0;
    let backing = Arc::new(backing);
    let disk = region(n, &backing, readonly, &status)?;
    let mut devices = ATTACHED.lock();
    if devices[n].is_some() {
        return Err(LinuxError::EBUSY.into());
    }
    devices[n] = Some(Attached {
        disk,
        backing,
        readonly,
        status,
    });
    Ok(())
}
pub fn detach(n: usize) -> AxResult {
    let mut devices = ATTACHED.lock();
    let entry = devices[n].as_ref().ok_or(LinuxError::ENXIO)?;
    if Arc::strong_count(&entry.disk) != 1 {
        return Err(LinuxError::EBUSY.into());
    }
    devices[n] = None;
    Ok(())
}
pub fn configure(n: usize, info: Option<Status>) -> AxResult {
    let mut devices = ATTACHED.lock();
    let entry = devices[n].as_mut().ok_or(LinuxError::ENXIO)?;
    if Arc::strong_count(&entry.disk) != 1 {
        return Err(LinuxError::EBUSY.into());
    }
    let status = info.unwrap_or_else(|| entry.status.clone());
    entry.disk = region(n, &entry.backing, entry.readonly, &status)?;
    entry.status = status;
    Ok(())
}
pub fn status(n: usize) -> AxResult<(Status, u64, u64, bool)> {
    let devices = ATTACHED.lock();
    let entry = devices[n].as_ref().ok_or(LinuxError::ENXIO)?;
    let (major, minor) = entry.backing.file_system.mapping_device();
    let dev = (u64::from(major) << 8) | u64::from(minor);
    Ok((
        entry.status.clone(),
        dev,
        entry.backing.file.as_ref().unwrap().metadata().ino,
        entry.readonly,
    ))
}
