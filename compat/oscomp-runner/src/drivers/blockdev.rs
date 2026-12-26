//! Block device views over the VirtIO disk shared with the EXT4 reader.

use alloc::sync::Arc;
use super::diskstats::{DiskStats, Operation};

use axerrno::{AxError, AxResult};
use axstd::os::arceos::api::fs::AxDisk;
use axstd::sync::Mutex;
use core::sync::atomic::{AtomicBool, Ordering};

const SECTOR_SIZE: usize = 512;

enum Backing { Virtio(Arc<Mutex<AxDisk>>), File(Arc<crate::process::FdEntry>) }

/// An addressable region of a disk, in bytes.
pub struct DiskRegion {
    node: &'static BlockNode,
    disk: Backing,
    start: u64,
    len: u64,
    fat_writable: bool,
    mounted: AtomicBool,
}

impl DiskRegion {
    pub(super) fn file(node: &'static BlockNode, fd: Arc<crate::process::FdEntry>, start: u64, len: u64, writable: bool) -> Arc<Self> {
        Arc::new(Self { node, disk: Backing::File(fd), start, len, fat_writable: writable, mounted: AtomicBool::new(false) })
    }

    pub fn path(&self) -> &'static str {
        self.node.path
    }

    pub fn size_bytes(&self) -> u64 {
        self.len
    }

    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> AxResult<usize> {
        let length = self.len.saturating_sub(offset).min(buf.len() as u64) as usize;
        if length == 0 {
            return Ok(0);
        }
        self.node.account(Operation::Read, || self.read_backing(offset, &mut buf[..length]))
    }

    fn read_backing(&self, offset: u64, buf: &mut [u8]) -> AxResult<usize> {
        let length = buf.len();
        let physical = match &self.disk {
            Backing::File(fd) => {
                let data = fd.read_file_at(self.start + offset, length)?;
                buf[..data.len()].copy_from_slice(&data);
                return Ok(data.len());
            }
            Backing::Virtio(disk) => disk,
        };
        let mut disk = physical.lock();
        let mut done = 0;
        while done < length {
            let n = disk
                .read_at(self.start + offset + done as u64, &mut buf[done..length])
                .map_err(|_| AxError::Io)?;
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(done)
    }

    pub(crate) fn claim_fat_mount(&self, writable: bool) -> AxResult {
        if writable && !self.fat_writable {
            return Err(AxError::ReadOnlyFilesystem);
        }
        if self.mounted.swap(true, Ordering::AcqRel) {
            return Err(AxError::from(axerrno::LinuxError::EBUSY));
        }
        Ok(())
    }

    pub(crate) fn release_fat_mount(&self) {
        self.mounted.store(false, Ordering::Release);
    }

    /// Filesystem-internal writes only, with the lock covering every sector's
    /// complete read-modify-write and the shared AxDisk cursor.
    pub(crate) fn write_fat_at(&self, offset: u64, buf: &[u8]) -> AxResult<usize> {
        if !self.fat_writable {
            return Err(AxError::ReadOnlyFilesystem);
        }
        if offset > self.len || (buf.len() as u64) > self.len - offset {
            return Err(AxError::from(axerrno::LinuxError::ENOSPC));
        }
        if buf.is_empty() { return Ok(0); }
        self.node.account(Operation::Write, || self.write_backing(offset, buf))
    }

    fn write_backing(&self, offset: u64, buf: &[u8]) -> AxResult<usize> {
        let physical = match &self.disk {
            Backing::File(fd) => return fd.write_file_at(Some(self.start + offset), buf).map(|(n, _)| n),
            Backing::Virtio(disk) => disk,
        };
        let mut disk = physical.lock();
        disk.set_position(self.start + offset);
        let mut done = 0;
        while done < buf.len() {
            let written = disk.write_one(&buf[done..]).map_err(|_| AxError::Io)?;
            if written == 0 {
                return Err(AxError::Io);
            }
            done += written;
        }
        Ok(done)
    }

    pub(crate) fn flush_fat(&self) -> AxResult {
        self.node.account(Operation::Flush, || {
            match &self.disk {
                Backing::Virtio(disk) => disk.lock().flush().map_err(|_| AxError::Io)?,
                Backing::File(fd) => fd.file_system.sync()?,
            }
            Ok(0)
        }).map(|_| ())
    }
}

pub struct BlockNode {
    pub name: &'static str,
    pub path: &'static str,
    pub major: u32,
    pub minor: u32,
    stats: DiskStats,
}

impl BlockNode {
    pub(super) const fn new(name: &'static str, path: &'static str, major: u32, minor: u32) -> Self {
        Self { name, path, major, minor, stats: DiskStats::new() }
    }

    pub(super) fn parent(&self) -> Option<&'static Self> {
        (self.major == NODES[0].major && self.minor != 0).then(|| &NODES[0])
    }

    fn account(&self, op: Operation, run: impl FnOnce() -> AxResult<usize>) -> AxResult<usize> {
        let parent = self.parent().map(|n| (n, n.stats.start()));
        let started = self.stats.start();
        let result = run();
        let bytes = result.as_ref().copied().unwrap_or(0);
        self.stats.finish(started, op, bytes);
        if let Some((parent, start)) = parent { parent.stats.finish(start, op, bytes); }
        result
    }

    pub(super) fn stats_line(&self) -> alloc::string::String { self.stats.render() }

    pub(super) fn read_only(&self) -> bool {
        self.device().is_some_and(|d| !d.fat_writable)
    }

    pub const fn rdev(&self) -> u64 {
        ((self.major as u64) << 8) | self.minor as u64
    }

    pub const fn block_size(&self) -> usize {
        SECTOR_SIZE
    }

    pub fn device(&self) -> Option<Arc<DiskRegion>> {
        if self.major == super::loopdev::MAJOR { super::loopdev::device(self.minor as usize) }
        else { DEVICES.lock()[self.minor as usize].clone() }
    }

    pub fn write_at(&self, offset: u64, data: &[u8]) -> AxResult<usize> {
        if self.major != super::loopdev::MAJOR { return Err(AxError::ReadOnlyFilesystem); }
        let disk = self.device().ok_or(axerrno::LinuxError::ENXIO)?;
        if !disk.fat_writable { return Err(AxError::ReadOnlyFilesystem); }
        let count = disk.len.saturating_sub(offset).min(data.len() as u64) as usize;
        if count == 0 { return if data.is_empty() { Ok(0) } else { Err(axerrno::LinuxError::ENOSPC.into()) }; }
        disk.write_fat_at(offset, &data[..count])
    }

    pub fn size_bytes(&self) -> u64 {
        self.device().map_or(0, |disk| disk.size_bytes())
    }

    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> AxResult<usize> {
        self.device().ok_or(axerrno::LinuxError::ENXIO)?.read_at(offset, buf)
    }
}

impl core::fmt::Debug for BlockNode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.path)
    }
}

const fn disk_node(name: &'static str, path: &'static str, minor: u32) -> BlockNode {
    BlockNode::new(name, path, 254, minor)
}

static NODES: [BlockNode; 5] = [
    disk_node("vda", "/dev/vda", 0),
    disk_node("vda1", "/dev/vda1", 1),
    disk_node("vda2", "/dev/vda2", 2),
    disk_node("vda3", "/dev/vda3", 3),
    disk_node("vda4", "/dev/vda4", 4),
];

static DEVICES: Mutex<[Option<Arc<DiskRegion>>; NODES.len()]> =
    Mutex::new([const { None }; NODES.len()]);

pub fn nodes() -> impl Iterator<Item = &'static BlockNode> {
    NODES.iter().filter(|node| node.device().is_some()).chain(super::loopdev::NODES.iter())
}

pub fn lookup(path: &str) -> Option<&'static BlockNode> {
    nodes().find(|node| node.path == path)
}

/// Read the primary MBR entries. Extended and GPT partition tables require a
/// different parser and are not exposed as filesystem devices.
fn primary_partitions(sector: &[u8; SECTOR_SIZE], disk_len: u64) -> [Option<(u64, u64, bool)>; 4] {
    let table = &sector[446..510];
    let mut partitions = [None; 4];
    if sector[510..] != [0x55, 0xaa] || table.chunks_exact(16).any(|entry| entry[4] == 0xee) {
        return partitions;
    }

    for (index, entry) in table.chunks_exact(16).enumerate() {
        if !matches!(entry[0], 0 | 0x80) || matches!(entry[4], 0 | 0x05 | 0x0f | 0x85) {
            continue;
        }
        let start =
            u64::from(u32::from_le_bytes(entry[8..12].try_into().unwrap())) * SECTOR_SIZE as u64;
        let length =
            u64::from(u32::from_le_bytes(entry[12..16].try_into().unwrap())) * SECTOR_SIZE as u64;
        let end = start + length;
        if start == 0 || length == 0 || end > disk_len {
            continue;
        }
        if partitions
            .iter()
            .flatten()
            .any(|&(offset, size, _)| start < offset + size && offset < end)
        {
            continue;
        }
        let fat = matches!(entry[4], 0x01 | 0x04 | 0x06 | 0x0b | 0x0c | 0x0e);
        partitions[index] = Some((start, length, fat));
    }
    partitions
}

/// Retain the whole disk and its valid primary partitions before mounting EXT4.
pub fn register_root(disk: Arc<Mutex<AxDisk>>) -> Arc<DiskRegion> {
    let mut sector = [0; SECTOR_SIZE];
    let (len, has_sector) = {
        let mut disk = disk.lock();
        let len = disk.size();
        (
            len,
            len >= SECTOR_SIZE as u64 && matches!(disk.read_at(0, &mut sector), Ok(SECTOR_SIZE)),
        )
    };
    let root = Arc::new(DiskRegion {
        node: &NODES[0],
        disk: Backing::Virtio(disk.clone()),
        start: 0,
        len,
        fat_writable: false,
        mounted: AtomicBool::new(false),
    });
    let mut devices = DEVICES.lock();
    devices[0] = Some(root.clone());
    if has_sector {
        for (index, range) in primary_partitions(&sector, len).into_iter().enumerate() {
            devices[index + 1] = range.map(|(start, len, fat_writable)| {
                Arc::new(DiskRegion {
                    node: &NODES[index + 1],
                    disk: Backing::Virtio(disk.clone()),
                    start,
                    len,
                    fat_writable,
                    mounted: AtomicBool::new(false),
                })
            });
        }
    }
    root
}
