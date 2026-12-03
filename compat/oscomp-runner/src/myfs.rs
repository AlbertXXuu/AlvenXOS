extern crate alloc;

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use axfs_vfs::VfsOps;
use axstd::os::arceos::api::fs::{AxDisk, MyFileSystemIf};
use axstd::sync::Mutex;
use core::error::Error;
use core::fmt::{self, Display, Formatter};

use crate::{
    drivers::blockdev::{self, DiskRegion},
    ext4_vfs::Ext4FileSystem,
};

/// Adapter from a disk or partition to the `Ext4Read` trait used by `ext4_view`.
struct DiskReader {
    disk: Arc<DiskRegion>,
    cache_start: u64,
    cache: Vec<u8>,
    misses: usize,
}

impl DiskReader {
    fn new(disk: Arc<DiskRegion>) -> Self {
        Self {
            disk,
            cache_start: 0,
            cache: Vec::new(),
            misses: 0,
        }
    }
}

// ext4_view issues 32 KiB reads. Match that size: larger requests spend
// more time in the virtio path without helping the common sequential case.
const READAHEAD_BYTES: usize = 32 * 1024;

#[derive(Debug)]
struct DiskIoError;

impl Display for DiskIoError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("block device I/O error")
    }
}

impl Error for DiskIoError {}

impl ext4_view::Ext4Read for DiskReader {
    fn read(
        &mut self,
        start_byte: u64,
        dst: &mut [u8],
    ) -> Result<(), Box<dyn Error + Send + Sync + 'static>> {
        let need = dst.len();
        if need == 0 {
            return Ok(());
        }

        // Serve from the readahead cache when possible. ext4_view asks for
        // one filesystem block at a time; without this, a contiguous 1.7MB
        // binary becomes hundreds of virtio requests.
        if start_byte >= self.cache_start
            && start_byte + need as u64 <= self.cache_start + self.cache.len() as u64
        {
            let off = (start_byte - self.cache_start) as usize;
            dst.copy_from_slice(&self.cache[off..off + need]);
            return Ok(());
        }

        self.misses += 1;
        if self.misses <= 40 {
            println!(
                "[disk] miss #{} start={} need={} cache={}..{}",
                self.misses,
                start_byte,
                need,
                self.cache_start,
                self.cache_start + self.cache.len() as u64
            );
        }

        let available = self.disk.size_bytes().saturating_sub(start_byte) as usize;
        let want = core::cmp::min(core::cmp::max(READAHEAD_BYTES, need), available);
        if want < need {
            return Err(Box::new(DiskIoError));
        }

        let mut buf = vec![0u8; want];
        if self.disk.read_at(start_byte, &mut buf) != Ok(want) {
            return Err(Box::new(DiskIoError));
        }

        dst.copy_from_slice(&buf[..need]);
        self.cache_start = start_byte;
        self.cache = buf;
        Ok(())
    }
}

static EXT4_ROOT: Mutex<Option<(&'static str, Arc<Ext4FileSystem>)>> = Mutex::new(None);

pub fn root_read_link(path: &str) -> Option<alloc::string::String> {
    let root = EXT4_ROOT.lock().as_ref()?.1.clone();
    root.read_link(path)
}

pub fn advise_root_file(path: &str, size: u64, offset: u64, len: u64, advice: u32) {
    let volume = EXT4_ROOT.lock().as_ref().map(|(_, root)| root.clone());
    if let Some(volume) = volume { volume.advise(path, size, offset, len, advice); }
}

pub fn root_metadata(path: &str) -> Option<ext4_view::Metadata> {
    let root = EXT4_ROOT.lock().as_ref()?.1.clone();
    root.metadata(path)
}

pub fn root_mount() -> (&'static str, &'static str, &'static str) {
    match EXT4_ROOT.lock().as_ref() {
        Some(&(source, _)) => (source, "ext4", "ro"),
        None => ("none", "ramfs", "rw"),
    }
}

/// Read allocation counters from the mounted, read-only EXT4 superblock.
pub fn ext4_stats() -> axerrno::AxResult<Option<crate::memfs::FsStats>> {
    let Some(source) = EXT4_ROOT.lock().as_ref().map(|(source, _)| *source) else { return Ok(None) };
    let device = blockdev::lookup(source).and_then(|node| node.device()).ok_or(axerrno::AxError::Io)?;
    let mut sb = [0u8; 1024];
    if device.read_at(1024, &mut sb)? != sb.len() {
        return Err(axerrno::AxError::Io);
    }
    let word = |offset: usize| u32::from_le_bytes(sb[offset..offset + 4].try_into().unwrap());
    let count = |lo, hi| {
        let high = if word(0x60) & 0x80 != 0 { word(hi) } else { 0 };
        (u64::from(high) << 32) | u64::from(word(lo))
    };
    let block_size = 1024u64.checked_shl(word(0x18)).ok_or(axerrno::AxError::Io)?;
    let free = count(0x0c, 0x158);
    // s_overhead_clusters is in cluster units for BIGALLOC filesystems.
    let cluster_shift = word(0x1c).saturating_sub(word(0x18));
    let overhead = u64::from(word(0x248)).checked_shl(cluster_shift).ok_or(axerrno::AxError::Io)?;
    Ok(Some(crate::memfs::FsStats {
        magic: 0xef53,
        block_size,
        blocks: count(0x04, 0x150).saturating_sub(overhead),
        free,
        available: free.saturating_sub(count(0x08, 0x154)),
        files: u64::from(word(0)),
        free_files: u64::from(word(0x10)),
        readonly: true,
    }))
}

struct CompatFs;

#[crate_interface::impl_interface]
impl MyFileSystemIf for CompatFs {
    fn new_myfs(disk: AxDisk) -> Arc<dyn VfsOps> {
        println!("[myfs] mounting ext4 (read-only) via ext4_view...");
        let whole_disk = blockdev::register_root(Arc::new(Mutex::new(disk)));
        let mount_ext4 = |region: Arc<DiskRegion>| {
            let source = region.path();
            Ext4FileSystem::new(DiskReader::new(region)).map(|fs| (source, fs))
        };
        let root = mount_ext4(whole_disk);
        let root = root.or_else(|error| {
            match blockdev::lookup("/dev/vda1").and_then(|node| node.device()) {
                Some(partition) => {
                    println!("[myfs] trying EXT4 root on /dev/vda1");
                    mount_ext4(partition)
                }
                None => Err(error),
            }
        });

        match root {
            Ok((source, fs)) => {
                let fs = Arc::new(fs);
                *EXT4_ROOT.lock() = Some((source, fs.clone()));
                println!("[myfs] ext4 mounted successfully");
                fs
            }
            Err(e) => {
                println!(
                    "[myfs] failed to mount ext4: {:?}; falling back to ramfs",
                    e
                );
                Arc::new(axfs_ramfs::RamFileSystem::new())
            }
        }
    }
}
