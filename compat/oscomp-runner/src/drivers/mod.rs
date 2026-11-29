//! 阶段 8：设备层 —— 设备发现、驱动注册、设备节点与中断注册。
//!
//! ArceOS 的 `axdriver` 负责**发现**硬件（MMIO 扫描 / PCI 枚举）并把探测到的
//! 驱动交给上层：块设备进 `axfs`（挂根文件系统），网卡进 `axnet`（smoltcp）。
//! 这一层是内核视角的"设备"，用户态还看不到它们 —— 没有 `/dev/vda`，没有
//! `/dev/urandom`，也没有 `/proc/devices`、`/proc/interrupts`。
//!
//! 本模块补的就是这条缺口，分三块：
//!
//! | 模块 | 作用 |
//! |------|------|
//! | [`chardev`] | 字符设备驱动框架 + `/dev/{null,zero,full,random,urandom,tty,console}` |
//! | [`blockdev`] | 块设备驱动框架 + `/dev/vda`（根分区所在盘） |
//! | [`irqstat`] | 中断注册表 + 每源计数（`/proc/interrupts` 的数据源） |
//!
//! [`init`] 在 `main()` 里调用一次，把三类设备登记进全局注册表，
//! [`proc_devices`] 则把注册表渲染成 Linux 的 `/proc/devices` 文本。
//! 网卡通过 `axnet::device_info()` 查询（名字 / MAC / IPv4），因此这里不需要
//! 自己保存网卡状态。
//!
//! "注册"与"发现"是分开的两件事：硬件发现由 `axdriver` 在 runtime 初始化时
//! 完成（`main` 之前），而设备节点是这里按需登记的 —— 这样即使某个设备没被
//! 探测到（比如 QEMU 没接盘），内核也不会 panic，只是 `/dev` 里少一个节点。

extern crate alloc;

pub mod blockdev;
pub mod chardev;
pub mod irqstat;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use self::blockdev::BlockDevice;
use axsync::Mutex;

/// 设备类别（`/proc/devices` 的分节依据）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceClass {
    Char,
    Block,
    Net,
}

impl DeviceClass {
    /// 小写标签，用于日志。
    pub const fn label(self) -> &'static str {
        match self {
            DeviceClass::Char => "char",
            DeviceClass::Block => "block",
            DeviceClass::Net => "net",
        }
    }
}

/// 一条设备记录。
///
/// 不带 trait object：注册表只描述"有这个设备、主次设备号是多少、谁驱动它"，
/// 真正的读写入口在 [`chardev::CharNode`] / [`blockdev::BlockNode`] 里，
/// 由 `FdKind` 直接持有 —— 这样 `read`/`write` 路径不需要再查表。
#[derive(Debug, Clone)]
pub struct DeviceRecord {
    pub class: DeviceClass,
    /// 驱动名（`/proc/devices` 里 major 右侧那一列，例如 `mem`、`virtblk`）。
    pub name: String,
    /// 设备节点路径（`/dev/null`），网卡则是接口名（`eth0`）。
    pub path: String,
    pub major: u32,
    pub minor: u32,
    /// 一句话描述：具体驱动/硬件，写进日志与 `/proc/devices` 的注释行。
    pub detail: String,
}

/// 全局设备注册表。
///
/// 只在初始化与读取 `/proc/devices` 时访问，读写路径不碰它（避免每读一个
/// 字节就拿一把全局锁）。
static REGISTRY: Mutex<Vec<DeviceRecord>> = Mutex::new(Vec::new());

/// 登记一个设备，重复登记（同路径）时更新而非追加。
pub fn register(record: DeviceRecord) {
    let mut reg = REGISTRY.lock();
    if let Some(slot) = reg.iter_mut().find(|r| r.path == record.path) {
        *slot = record;
    } else {
        reg.push(record);
    }
}

/// 注册表的快照（按类别、主设备号排序）。
pub fn devices() -> Vec<DeviceRecord> {
    let mut out = REGISTRY.lock().clone();
    out.sort_by(|a, b| {
        (a.class.label(), a.major, a.minor).cmp(&(b.class.label(), b.major, b.minor))
    });
    out
}


/// 初始化设备层：登记字符设备、块设备与网卡，并把结果打印出来。
///
/// 必须在 ArceOS runtime（`axdriver::init_drivers` / `axfs::init_filesystems` /
/// `axnet::init_network`）之后调用 —— 也就是在 `main()` 里：
/// 硬件发现已经做完，这里只是把结果翻译成设备节点。
pub fn init() {
    // 0. 中断源登记：`/proc/interrupts` 至少要有名字。
    //
    // RISC-V 上 `crate::irq::init()` 会逐个登记外部中断源（UART0 → `uart0`），
    // LoongArch 目前只使能了时钟线（`ECFG`），所以这里统一先登记时钟源 ——
    // 两个架构都走得到这一行。
    irqstat::register(irqstat::timer_irq(), "timer");

    // 1. 字符设备：驱动框架自带，节点是静态表。
    for node in chardev::nodes() {
        register(DeviceRecord {
            class: DeviceClass::Char,
            name: node.name.to_string(),
            path: node.path.to_string(),
            major: node.major,
            minor: node.minor,
            detail: format!(
                "{} / {}:{} ({})",
                node.driver.description(),
                node.major,
                node.minor,
                node.driver.name()
            ),
        });
    }

    // 2. 块设备：只有根分区那块盘（`myfs.rs` 挂载时登记的）。
    match blockdev::root() {
        Some(disk) => {
            let node = blockdev::root_node();
            register(DeviceRecord {
                class: DeviceClass::Block,
                name: node.name.to_string(),
                path: node.path.to_string(),
                major: node.major,
                minor: node.minor,
                detail: format!(
                    "{} ({} MiB, {} B/block)",
                    disk.name(),
                    disk.size_bytes() / (1024 * 1024),
                    disk.block_size()
                ),
            });
        }
        None => axlog::warn!("no block device registered: /dev/vda will not exist"),
    }

    // 3. 网卡：由 `axnet` 提供名字/MAC/IPv4。
    match axnet::device_info() {
        Some((name, mac, ip)) => {
            let ip = match ip {
                Some(ip) => format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]),
                None => String::from("unconfigured"),
            };
            let detail = format!(
                "mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}, ip {ip}",
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
            );
            register(DeviceRecord {
                class: DeviceClass::Net,
                name: String::from("virtio_net"),
                path: name.clone(),
                major: 0,
                minor: 0,
                detail,
            });
            println!("[dev] net {} ({})", name, ip);
        }
        None => {
            // 没有网卡时 `axnet::init_network` 已经 panic 了，走到这里说明
            // 网络栈还没起来：不要打印误导性的 "eth0"。
            axlog::warn!("network stack is not initialized: no NIC record registered");
        }
    }

    println!("[dev] {} device(s) registered", REGISTRY.lock().len());
}

/// 渲染 `/proc/devices`。
///
/// 格式照抄 Linux：先 `Character devices:` 再 `Block devices:`，
/// 每行 `<major> <driver>`；网卡没有主设备号，单独放在最后一节。
pub fn proc_devices() -> String {
    let devices = devices();
    let mut out = String::from("Character devices:\n");
    for d in devices.iter().filter(|d| d.class == DeviceClass::Char) {
        out.push_str(&format!("{:>4} {}\n", d.major, d.name));
    }
    out.push_str("Block devices:\n");
    for d in devices.iter().filter(|d| d.class == DeviceClass::Block) {
        out.push_str(&format!("{:>4} {}\n", d.major, d.name));
    }
    let nets: Vec<_> = devices
        .iter()
        .filter(|d| d.class == DeviceClass::Net)
        .collect();
    if !nets.is_empty() {
        out.push_str("Network devices:\n");
        for d in nets {
            out.push_str(&format!("  {}: {} ({})\n", d.path, d.name, d.detail));
        }
    }
    out
}

/// 一行一个设备的调试输出（启动日志用）。
pub fn describe(record: &DeviceRecord) -> String {
    format!(
        "{:<5} {:>4}:{:<3} {} [{}] {}",
        record.class.label(),
        record.major,
        record.minor,
        record.path,
        record.name,
        record.detail
    )
}
