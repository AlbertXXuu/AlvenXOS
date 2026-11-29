extern crate alloc;

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use axfs_vfs::VfsOps;
use axstd::os::arceos::api::fs::{AxDisk, MyFileSystemIf};
use axstd::sync::Mutex;
use core::error::Error;
use core::fmt::{self, Display, Formatter};

use crate::ext4_vfs::Ext4FileSystem;

/// Adapter from ArceOS `AxDisk` to the `Ext4Read` trait used by `ext4_view`.
struct DiskReader {
    disk: Arc<Mutex<AxDisk>>,
    cache_start: u64,
    cache: Vec<u8>,
    disk_size: u64,
    misses: usize,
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
                self.misses, start_byte, need,
                self.cache_start, self.cache_start + self.cache.len() as u64
            );
        }

        let available = self.disk_size.saturating_sub(start_byte) as usize;
        let want = core::cmp::min(core::cmp::max(READAHEAD_BYTES, need), available);
        if want < need {
            return Err(Box::new(DiskIoError));
        }

        let mut buf = vec![0u8; want];
        let mut done = 0;
        while done < want {
            let n = self
                .disk
                .lock()
                .read_at(start_byte + done as u64, &mut buf[done..])
                .map_err(|_| Box::new(DiskIoError) as Box<dyn Error + Send + Sync>)?;
            if n == 0 {
                return Err(Box::new(DiskIoError));
            }
            done += n;
        }

        dst.copy_from_slice(&buf[..need]);
        self.cache_start = start_byte;
        self.cache = buf;
        Ok(())
    }
}

struct CompatFs;

#[crate_interface::impl_interface]
impl MyFileSystemIf for CompatFs {
    fn new_myfs(disk: AxDisk) -> Arc<dyn VfsOps> {
        println!("[myfs] mounting ext4 (read-only) via ext4_view...");
        let disk_size = disk.size();
        let disk = Arc::new(Mutex::new(disk));
        // 阶段 8：把这块盘再登记一份，`/dev/vda` 才有东西可读。共享同一个
        // `AxDisk`（同一组 virtio 队列），所以裸设备读和文件系统读不会打架。
        crate::drivers::blockdev::register_root(disk.clone());
        let reader = DiskReader {
            disk,
            cache_start: 0,
            cache: Vec::new(),
            disk_size,
            misses: 0,
        };

        match ext4_view::Ext4::load(Box::new(reader)) {
            Ok(ext4) => {
                println!("[myfs] ext4 mounted successfully");
                Arc::new(Ext4FileSystem::new(ext4))
            }
            Err(e) => {
                println!("[myfs] failed to mount ext4: {:?}; falling back to ramfs", e);
                Arc::new(axfs_ramfs::RamFileSystem::new())
            }
        }
    }
}
