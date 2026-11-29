//! 块设备驱动框架与 `/dev/vda`。
//!
//! ArceOS 的 `axfs::init_filesystems` 会把探测到的第一块盘（`virtio-blk` 或
//! `ramdisk`）**拿走**去挂根文件系统，之后用户态就再也看不到它了 —— 没有
//! `/dev/vda`，没法 `dd`，也没法读分区表。本模块在挂载时把同一块盘的
//! `Arc` 复制一份登记下来，于是：
//!
//! * `/dev/vda` 可以按字节 `read`/`lseek`（偏移即字节偏移，不做块对齐要求，
//!   与 Linux 的块设备节点一致 —— 内核在驱动层做缓存）；
//! * `ioctl(BLKGETSIZE64)` / `ioctl(BLKSSZGET)` 能问出容量与块大小；
//! * `stat()` 返回 `S_IFBLK` 与真实的 `st_rdev`。
//!
//! 根分区是**只读**挂载（`ext4_view`），所以写路径统一返回
//! `EACCES`，而不是让 `write` 在 virtio 队列里悄悄失败。

use alloc::sync::Arc;

use axerrno::{AxError, AxResult};
use axstd::os::arceos::api::fs::AxDisk;
use axsync::Mutex;

/// 块设备驱动接口。
///
/// 与 [`crate::drivers::chardev::CharDevice`] 同构，区别只在"按偏移读写"：
/// 块设备可寻址，且没有 EOF 的概念（越界读返回 0 字节）。
pub trait BlockDevice: Send + Sync {
    /// 驱动名（`/proc/devices` 的 `Block devices:` 一节）。
    fn name(&self) -> &'static str;

    /// 容量（字节）。
    fn size_bytes(&self) -> u64;

    /// 逻辑块大小（Linux 的 `BLKSSZGET`）。
    fn block_size(&self) -> usize {
        512
    }

    /// 从 `offset` 处读，返回读到的字节数（0 表示越界）。
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> AxResult<usize>;

    /// 从 `offset` 处写，返回写入的字节数。
    fn write_at(&self, offset: u64, buf: &[u8]) -> AxResult<usize>;
}

/// 一个块设备节点：`dev_t` + 路径。
///
/// 只有一块盘，所以驱动本身通过 [`root`] 取，节点不持有设备指针 ——
/// 这样 `FdKind` 可以只存一个 `&'static BlockNode`（`Copy`），
/// 而 `Arc` 的引用计数不会跟着 fd 复制而漂移。
pub struct BlockNode {
    pub name: &'static str,
    pub path: &'static str,
    pub major: u32,
    pub minor: u32,
}

impl BlockNode {
    /// Linux 的 `dev_t`（`major << 8 | minor`）。
    pub const fn rdev(&self) -> u64 {
        ((self.major as u64) << 8) | self.minor as u64
    }
}

impl core::fmt::Debug for BlockNode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.path)
    }
}

/// 根文件系统所在盘：`/dev/vda`。
///
/// 主设备号 254 是 Linux 给 virtio-blk 分配的动态主设备号里最常见的一个；
/// 这里固定下来只是为了让 `stat` 的输出稳定、可比对。
static VDA: BlockNode = BlockNode {
    name: "vda",
    path: "/dev/vda",
    major: 254,
    minor: 0,
};

/// `/dev/vda` 的节点描述。
pub fn root_node() -> &'static BlockNode {
    &VDA
}

/// 按路径查块设备节点。
pub fn lookup(path: &str) -> Option<&'static BlockNode> {
    (path == VDA.path).then_some(&VDA)
}

/// 根盘驱动：`axfs` 挂载时用的那块盘。
///
/// `disk` 的类型必须与 `axfs` 自己用的完全一致
/// （`Arc<axstd::sync::Mutex<AxDisk>>`）：它是一把**会让出 CPU 的**睡眠锁，
/// 因为持有它的线程可能正在等 virtio 完成一次 32 KiB 读 —— 换成自旋锁会
/// 在单核上把别的任务饿死。
pub struct RootDisk {
    disk: Arc<axstd::sync::Mutex<AxDisk>>,
}

impl BlockDevice for RootDisk {
    fn name(&self) -> &'static str {
        // 具体名字（`virtio-blk` / `ramdisk`）在 `AxDisk` 里，
        // 但那是个 `&str` 不是 `&'static str`，所以这里报设备节点名。
        "vda"
    }

    fn size_bytes(&self) -> u64 {
        self.disk.lock().size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> AxResult<usize> {
        let mut done = 0;
        while done < buf.len() {
            let n = self
                .disk
                .lock()
                .read_at(offset + done as u64, &mut buf[done..])
                .map_err(|_| AxError::Io)?;
            if n == 0 {
                break;
            }
            done += n;
        }
        Ok(done)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> AxResult<usize> {
        // 根文件系统是只读的（`ext4_view`），写盘只会让镜像和页缓存不一致。
        // `EROFS` 比 `EACCES` 更准确：设备在，权限也对，就是文件系统只读。
        Err(AxError::ReadOnlyFilesystem)
    }
}

/// 根盘（`None` 表示还没挂载 / 没有块设备）。
static ROOT: Mutex<Option<Arc<RootDisk>>> = Mutex::new(None);

/// 由 `myfs.rs` 在挂载前调用：把 `axfs` 拿走的盘再登记一份。
///
/// 传的是 `Arc<Mutex<AxDisk>>` 的克隆，所以 `axfs` 的读路径与 `/dev/vda`
/// 共享同一个 `AxDisk`（同一组 virtio 队列、同一个块缓存），不会出现两份
/// 互相不知道的缓存。
pub fn register_root(disk: Arc<axstd::sync::Mutex<AxDisk>>) {
    *ROOT.lock() = Some(Arc::new(RootDisk { disk }));
}

/// 取根盘驱动（`/dev/vda` 的读写入口）。
pub fn root() -> Option<Arc<RootDisk>> {
    ROOT.lock().clone()
}

/// 根盘容量（字节）；没挂载时为 0。
pub fn root_size_bytes() -> u64 {
    root().map(|d| d.size_bytes()).unwrap_or(0)
}

/// 根盘逻辑块大小（`BLKSSZGET`）。
///
/// 没挂载时也报 512：这是 virtio-blk 的扇区大小，也是 Linux 对"块设备存在
/// 但暂时读不到"时最不意外的答案。
pub fn root_block_size() -> usize {
    root().map(|d| d.block_size()).unwrap_or(512)
}

/// 从根盘按字节偏移读（`/dev/vda` 的 `read`/`pread` 路径）。
///
/// 用于 `syscall.rs` 的地方不引入 [`BlockDevice`] trait，避免把驱动接口
/// 泄漏到 syscall 层。
pub fn read_root_at(offset: u64, buf: &mut [u8]) -> AxResult<usize> {
    match root() {
        Some(dev) => dev.read_at(offset, buf),
        None => Err(AxError::NotFound),
    }
}

/// 往根盘写（`/dev/vda` 的 `write`/`pwrite` 路径）。
///
/// 根分区只读，所以现在总是 `EROFS`；保留这个入口是为了让"块设备可写"
/// 这件事只有一个开关（`RootDisk::write_at`），而不是散落在 syscall 里。
pub fn write_root_at(offset: u64, buf: &[u8]) -> AxResult<usize> {
    match root() {
        Some(dev) => dev.write_at(offset, buf),
        None => Err(AxError::NotFound),
    }
}

