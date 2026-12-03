//! 字符设备驱动框架与 `/dev` 下的字符设备节点。
//!
//! Linux 的字符设备是"一个 `(major, minor)` + 一组 `file_operations`"。
//! 这里用等价的两层：
//!
//! * [`CharDevice`] —— 驱动（`file_operations`），纯函数集合，没有状态；
//! * [`CharNode`] —— 设备节点（`dev_t` + 驱动指针），静态表 [`NODES`] 就是
//!   `/dev` 目录的内容。
//!
//! `open("/dev/xxx")` 时由 [`lookup`] 找到节点，`FdKind::Char(&'static CharNode)`
//! 记在 fd 表里；之后每次 `read`/`write`/`poll` 直接走驱动，不再查表。
//!
//! 已实现的设备（主次设备号与 Linux 一致，便于 `ls -l /dev` 之类的程序）：
//!
//! | 节点 | dev_t | 语义 |
//! |------|-------|------|
//! | `/dev/null` | 1:3 | 读 EOF，写丢弃 |
//! | `/dev/zero` | 1:5 | 读全零，写丢弃 |
//! | `/dev/full` | 1:7 | 读全零，写 `ENOSPC` |
//! | `/dev/random` | 1:8 | 随机字节（不阻塞：没有熵池可等） |
//! | `/dev/urandom` | 1:9 | 随机字节 |
//! | `/dev/tty` | 5:0 | 控制终端：读写串口 |
//! | `/dev/console` | 5:1 | 系统控制台：读写串口 |
//!
//! `/dev/stdin`、`/dev/stdout`、`/dev/stderr` 不在这里：它们由 PCB 的
//! `FdKind::{Stdin,Stdout,StdErr}` 直接表达（要参与输出捕获/重定向），
//! 语义与终端一致。

use core::sync::atomic::{AtomicU64, Ordering};

use axerrno::{AxError, AxResult};

/// 字符设备驱动接口（对应 Linux 的 `struct file_operations`）。
///
/// 全部方法都取 `&self`：驱动是**无状态**的静态对象，可同时被多个进程
/// 打开；需要可变状态时放进静态对象里（例如串口环形缓冲区
/// `crate::irq::uart::RX_RING`），由驱动自己加锁。
pub trait CharDevice: Send + Sync {
    /// 驱动名，写进 `/proc/devices`（如 `mem`、`tty`）。
    fn name(&self) -> &'static str;

    /// 一句话描述，写进启动日志。
    fn description(&self) -> &'static str {
        "character device"
    }

    /// 读：返回实际读到的字节数，`0` 表示 EOF。
    fn read(&self, buf: &mut [u8]) -> AxResult<usize>;

    /// 写：返回实际写出的字节数。
    fn write(&self, buf: &[u8]) -> AxResult<usize>;

    /// `poll` 就绪状态 `(可读, 可写)`。
    fn ready(&self) -> (bool, bool) {
        (true, true)
    }

    /// 是否是终端（`isatty` 的依据）。
    fn is_tty(&self) -> bool {
        false
    }
}

/// 一个字符设备节点：`dev_t` + 驱动。
pub struct CharNode {
    /// 驱动名（`/proc/devices` 用）。
    pub name: &'static str,
    /// 节点路径。
    pub path: &'static str,
    pub major: u32,
    pub minor: u32,
    pub driver: &'static dyn CharDevice,
}

impl CharNode {
    /// 拼成 Linux 的 `dev_t`（`stat.st_rdev`）：`major << 8 | minor`。
    pub const fn rdev(&self) -> u64 {
        ((self.major as u64) << 8) | self.minor as u64
    }
}

impl core::fmt::Debug for CharNode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.path)
    }
}


// ============================================================
// `/dev/mem` 类设备：null / zero / full
// ============================================================

/// `/dev/mem` 一族的三种语义，靠同一个驱动的 `kind` 区分。
enum MemDevKind {
    Null,
    Zero,
    Full,
}

struct MemDev {
    kind: MemDevKind,
}

impl CharDevice for MemDev {
    fn name(&self) -> &'static str {
        "mem"
    }

    fn description(&self) -> &'static str {
        match self.kind {
            MemDevKind::Null => "data sink",
            MemDevKind::Zero => "infinite zeroes",
            MemDevKind::Full => "write returns ENOSPC",
        }
    }

    fn read(&self, buf: &mut [u8]) -> AxResult<usize> {
        match self.kind {
            // Linux：`/dev/null` 读是 EOF，`/dev/full` 读也是 EOF。
            MemDevKind::Null | MemDevKind::Full => Ok(0),
            MemDevKind::Zero => {
                buf.fill(0);
                Ok(buf.len())
            }
        }
    }

    fn write(&self, buf: &[u8]) -> AxResult<usize> {
        match self.kind {
            // 写 `/dev/full` 永远是 ENOSPC —— 这是它唯一的用途
            // （程序用它测试"磁盘写满"的错误处理路径）。
            MemDevKind::Full => Err(AxError::StorageFull),
            MemDevKind::Null | MemDevKind::Zero => Ok(buf.len()),
        }
    }
}

static NULL_DEV: MemDev = MemDev {
    kind: MemDevKind::Null,
};
static ZERO_DEV: MemDev = MemDev {
    kind: MemDevKind::Zero,
};
static FULL_DEV: MemDev = MemDev {
    kind: MemDevKind::Full,
};

// ============================================================
// 随机数：`/dev/random` / `/dev/urandom`
// ============================================================

/// 全局 DRBG 状态（xorshift64*）。
///
/// 每次调用都先与单调时钟异或，所以即使两个进程同时开跑也不会拿到同一串
/// 字节；`fetch`/`store` 用 `Relaxed` 就够 —— 这里要的是"不可预测"，
/// 不是"跨核顺序一致"。**不是密码学安全的**，但对 `getrandom(2)` 的使用
/// 者（`ASLR`、`mkstemp` 后缀、测试数据）完全够用，注释里写清楚比假装
/// 安全更有用。
static RNG_STATE: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);

/// 用 xorshift64* 填充 `out`。
///
/// `/dev/urandom`、`/dev/random` 与 `getrandom(2)` 共用这一份实现。
pub fn random_bytes(out: &mut [u8]) {
    if out.is_empty() {
        return;
    }
    let mut state = RNG_STATE.load(Ordering::Relaxed)
        ^ axhal::time::monotonic_time().as_nanos() as u64;
    for chunk in out.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let v = state.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes();
        chunk.copy_from_slice(&v[..chunk.len()]);
    }
    RNG_STATE.store(state, Ordering::Relaxed);
}

struct RandomDev;

impl CharDevice for RandomDev {
    fn name(&self) -> &'static str {
        "random"
    }

    fn description(&self) -> &'static str {
        "xorshift64* DRBG (not cryptographically secure)"
    }

    fn read(&self, buf: &mut [u8]) -> AxResult<usize> {
        // 真正的 `/dev/random` 会等熵池；这个内核没有熵源可等，退回
        // `/dev/urandom` 的语义而不是永久阻塞调用者。
        random_bytes(buf);
        Ok(buf.len())
    }

    fn write(&self, buf: &[u8]) -> AxResult<usize> {
        // Linux 允许写 `/dev/random`（混入熵），这里直接丢弃。
        Ok(buf.len())
    }
}

static RANDOM_DEV: RandomDev = RandomDev;


// ============================================================
// 终端：`/dev/tty` / `/dev/console`
// ============================================================

/// 串口终端驱动。
///
/// 输出走 `axhal::console`（与 `println!` 同一条路径，SBI/`uart` 由平台层
/// 选择），输入走 `crate::irq::read_stdin` —— 也就是 UART0 接收中断填满
/// 的那个环形缓冲区（只在 RISC-V 上存在）。没有按键到达时 `read` 返回 0
/// （非阻塞），这与本内核的 `stdin` 行为一致：程序要么先 `poll`，要么把 0
/// 当"暂时没有数据"。
struct TtyDev;

impl TtyDev {
    fn read_console(buf: &mut [u8]) -> usize {
        #[cfg(target_arch = "riscv64")]
        {
            crate::irq::read_stdin(buf)
        }
        #[cfg(not(target_arch = "riscv64"))]
        {
            // LoongArch 上 UART 接收中断还没有接管（`axplat` 的串口只写了
            // 输出路径），所以这里如实返回"没有数据"而不是假装读过。
            let _ = buf;
            0
        }
    }
}

impl CharDevice for TtyDev {
    fn name(&self) -> &'static str {
        "tty"
    }

    fn description(&self) -> &'static str {
        "16550-compatible serial console (RX via IRQ)"
    }

    fn read(&self, buf: &mut [u8]) -> AxResult<usize> {
        Ok(Self::read_console(buf))
    }

    fn write(&self, buf: &[u8]) -> AxResult<usize> {
        axhal::console::write_bytes(buf);
        Ok(buf.len())
    }

    fn is_tty(&self) -> bool {
        true
    }
}

static TTY_DEV: TtyDev = TtyDev;

// ============================================================
// 节点表
// ============================================================

static NULL_NODE: CharNode = CharNode {
    name: "null",
    path: "/dev/null",
    major: 1,
    minor: 3,
    driver: &NULL_DEV,
};
static ZERO_NODE: CharNode = CharNode {
    name: "zero",
    path: "/dev/zero",
    major: 1,
    minor: 5,
    driver: &ZERO_DEV,
};
static FULL_NODE: CharNode = CharNode {
    name: "full",
    path: "/dev/full",
    major: 1,
    minor: 7,
    driver: &FULL_DEV,
};
static RANDOM_NODE: CharNode = CharNode {
    name: "random",
    path: "/dev/random",
    major: 1,
    minor: 8,
    driver: &RANDOM_DEV,
};
static URANDOM_NODE: CharNode = CharNode {
    name: "urandom",
    path: "/dev/urandom",
    major: 1,
    minor: 9,
    driver: &RANDOM_DEV,
};
static TTY_NODE: CharNode = CharNode {
    name: "tty",
    path: "/dev/tty",
    major: 5,
    minor: 0,
    driver: &TTY_DEV,
};
static CONSOLE_NODE: CharNode = CharNode {
    name: "console",
    path: "/dev/console",
    major: 5,
    minor: 1,
    driver: &TTY_DEV,
};

/// `/dev` 里的字符设备节点表（顺序即 `/proc/devices` 的展示顺序）。
static NODES: &[&CharNode] = &[
    &super::loopdev::CONTROL,
    #[cfg(target_arch = "riscv64")]
    &super::rtc::NODE,
    &NULL_NODE,
    &ZERO_NODE,
    &FULL_NODE,
    &RANDOM_NODE,
    &URANDOM_NODE,
    &TTY_NODE,
    &CONSOLE_NODE,
];

/// 所有字符设备节点。
pub fn nodes() -> &'static [&'static CharNode] {
    NODES
}

/// 按路径查节点（`open("/dev/zero")` 的入口）。
///
/// 只接受**规范化后**的绝对路径：调用方已经做过 `memfs::resolve`，
/// 所以这里不需要处理 `.`/`..`/相对路径。
pub fn lookup(path: &str) -> Option<&'static CharNode> {
    NODES.iter().copied().find(|node| node.path == path)
}

/// 按 `(major, minor)` 查节点（`mknod` 出来的路径理论上可以这么找，
/// 现在只作调试用途）。
#[allow(dead_code)]
pub fn lookup_dev(major: u32, minor: u32) -> Option<&'static CharNode> {
    NODES
        .iter()
        .copied()
        .find(|node| node.major == major && node.minor == minor)
}

/// 该 fd 是否指向终端（`ioctl(TIOCGWINSZ)`/`isatty` 用）。
pub fn is_tty(node: &CharNode) -> bool {
    node.driver.is_tty()
}
