//! 维度一 / 三 / 六：进程模型里那些"不是 syscall 而是实体"的东西。
//!
//! 这里放的都是**纯数据**，不碰锁、不碰调度，方便 `process.rs` 直接内联到
//! PCB 里：
//!
//! | 结构 | 对应 Linux 概念 | 谁在用 |
//! |------|-----------------|--------|
//! | [`Cred`] | `struct cred`（uid/euid/suid/gid/egid/sgid/fsuid/fsgid） | `setuid(2)` 家族、信号发送权限、`/proc/<pid>/status` |
//! | [`Rlimits`] | `RLIMIT_*` | `prlimit64(2)`、`fork()` 的 `RLIMIT_NPROC`、`open()` 的 `RLIMIT_NOFILE` |
//! | [`Session`] | 会话 + **控制终端** + 前台进程组 | `setsid()`、`TIOCSCTTY`/`TIOCSPGRP`、会话首进程退出时的 `SIGHUP` |
//! | [`SigInfo`]/[`RtQueue`] | 实时信号队列（`sigqueue` 的载荷） | `rt_sigqueueinfo`、`rt_sigtimedwait` |
//! | [`Ptrace`] | `PTRACE_*` 的被追踪状态 | `ptrace(2)`、`WIFSTOPPED` 报告 |
//!
//! 设计上的一条线：**能存在多个副本的东西才放进这里**（凭证要能 fork 出新的
//! 一份、rlimit 要能每个进程不同），**全系统唯一的东西**（会话表）放在
//! [`crate::process::ProcessManager`] 里，由它按 `sid` 索引。

// 这个模块刻意把一整套"模型 API"都定义出来（比如 `Session::detached`、
// `SigInfo::SI_TKILL`、`RLimit` 的全部资源常量）。有些成员当前还没有调用点，
// 但它们的语义是维度的一部分（比如 16 条 rlimit 即使只有 3 条参与判定，
// `prlimit64` 也必须能读写全部 16 条），所以保留而不是删掉。
#![allow(dead_code)]


extern crate alloc;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use axerrno::LinuxError;
use axstd::sync::Mutex;

// ============================================================
// 凭证（Credentials）
// ============================================================

pub(crate) const CAP_SETGID: usize = 6;
pub(crate) const CAP_SETUID: usize = 7;
pub(crate) const CAP_SETPCAP: usize = 8;
pub(crate) const CAP_LAST: usize = 40;
const CAP_VALID_MASK: u64 = (1 << (CAP_LAST + 1)) - 1;
// Linux CAP_FS_SET, including CAP_LINUX_IMMUTABLE.
const CAP_FS_MASK: u64 = (1 << 0)  // CAP_CHOWN
    | (1 << 1)                    // CAP_DAC_OVERRIDE
    | (1 << 2)                    // CAP_DAC_READ_SEARCH
    | (1 << 3)                    // CAP_FOWNER
    | (1 << 4)                    // CAP_FSETID
    | (1 << 9)                    // CAP_LINUX_IMMUTABLE
    | (1 << 27)                   // CAP_MKNOD
    | (1 << 32);                  // CAP_MAC_OVERRIDE
const SECURE_NOROOT: u32 = 1;
const SECURE_NO_SETUID_FIXUP: u32 = 1 << 2;
const SECURE_KEEP_CAPS: u32 = 1 << 4;
const SECURE_KEEP_CAPS_LOCKED: u32 = SECURE_KEEP_CAPS << 1;
const SECURE_NO_CAP_AMBIENT_RAISE: u32 = 1 << 6;
const SECURE_ALL_BITS: u32 =
    SECURE_NOROOT | SECURE_NO_SETUID_FIXUP | SECURE_KEEP_CAPS | SECURE_NO_CAP_AMBIENT_RAISE;
const SECURE_ALL_LOCKS: u32 = SECURE_ALL_BITS << 1;

/// Capability sets belong to a task's credentials, independently of a shared VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub(crate) effective: u64,
    pub(crate) permitted: u64,
    pub(crate) inheritable: u64,
    pub(crate) bounding: u64,
    securebits: u32,
}

impl Capabilities {
    fn root() -> Self {
        Self {
            effective: CAP_VALID_MASK,
            permitted: CAP_VALID_MASK,
            inheritable: 0,
            bounding: CAP_VALID_MASK,
            securebits: 0,
        }
    }

    pub(crate) fn has(self, capability: usize) -> bool {
        capability <= CAP_LAST && self.effective & (1 << capability) != 0
    }

    pub(crate) fn set(
        &mut self,
        effective: u64,
        permitted: u64,
        inheritable: u64,
    ) -> Result<(), LinuxError> {
        let effective = effective & CAP_VALID_MASK;
        let permitted = permitted & CAP_VALID_MASK;
        let inheritable = inheritable & CAP_VALID_MASK;
        let additions = inheritable & !self.inheritable;
        if permitted & !self.permitted != 0
            || effective & !permitted != 0
            || additions & !self.bounding != 0
            || (!self.has(CAP_SETPCAP) && additions & !self.permitted != 0)
        {
            return Err(LinuxError::EPERM);
        }
        self.effective = effective;
        self.permitted = permitted;
        self.inheritable = inheritable;
        Ok(())
    }

    pub(crate) fn read_bounding(self, capability: usize) -> Result<bool, LinuxError> {
        if capability > CAP_LAST {
            return Err(LinuxError::EINVAL);
        }
        Ok(self.bounding & (1 << capability) != 0)
    }

    pub(crate) fn drop_bounding(&mut self, capability: usize) -> Result<(), LinuxError> {
        if !self.has(CAP_SETPCAP) {
            return Err(LinuxError::EPERM);
        }
        if capability > CAP_LAST {
            return Err(LinuxError::EINVAL);
        }
        self.bounding &= !(1 << capability);
        Ok(())
    }

    pub(crate) fn securebits(self) -> u32 {
        self.securebits
    }

    pub(crate) fn set_securebits(&mut self, bits: usize) -> Result<(), LinuxError> {
        if !self.has(CAP_SETPCAP) || bits & !((SECURE_ALL_BITS | SECURE_ALL_LOCKS) as usize) != 0 {
            return Err(LinuxError::EPERM);
        }
        let bits = bits as u32;
        let locked = self.securebits & SECURE_ALL_LOCKS;
        if locked & !bits != 0 || (locked >> 1) & (self.securebits ^ bits) != 0 {
            return Err(LinuxError::EPERM);
        }
        self.securebits = bits;
        Ok(())
    }

    pub(crate) fn keep_caps(self) -> bool {
        self.securebits & SECURE_KEEP_CAPS != 0
    }

    pub(crate) fn set_keep_caps(&mut self, keep: usize) -> Result<(), LinuxError> {
        if keep > 1 {
            return Err(LinuxError::EINVAL);
        }
        if self.securebits & SECURE_KEEP_CAPS_LOCKED != 0 {
            return Err(LinuxError::EPERM);
        }
        self.securebits = (self.securebits & !SECURE_KEEP_CAPS) | (keep as u32 * SECURE_KEEP_CAPS);
        Ok(())
    }
}

/// Linux task credentials and their capability sets.
///
/// `fsuid`/`fsgid` 单独存是因为文件访问检查用的是它们而不是 `euid`/`egid`
/// （`setfsuid(2)` 的存在意义），本项目在 `open`/`faccessat` 的权限检查里
/// 也按这个规则走。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cred {
    pub uid: u32,
    pub euid: u32,
    pub suid: u32,
    pub gid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub fsuid: u32,
    pub fsgid: u32,
    pub groups: Arc<alloc::vec::Vec<u32>>,
    pub capabilities: Capabilities,
}

/// Real IDs may switch to the old real or effective value. Effective IDs may
/// also use the saved value. The saved ID changes only for an explicit real
/// ID or for an effective ID different from the previous real ID.
fn update_real_effective(privileged: bool, old: [u32; 3], real: u32, effective: u32)
    -> Result<[u32; 3], ()>
{
    let [r, e, saved] = old;
    if !privileged && ((real != u32::MAX && real != r && real != e)
        || (effective != u32::MAX && !old.contains(&effective))) {
        return Err(());
    }
    let next_r = if real == u32::MAX { r } else { real };
    let next_e = if effective == u32::MAX { e } else { effective };
    let next_saved = if real != u32::MAX || (effective != u32::MAX && effective != r) {
        next_e
    } else { saved };
    Ok([next_r, next_e, next_saved])
}

impl Cred {
    pub fn in_group(&self, gid: u32) -> bool {
        self.fsgid == gid || self.groups.binary_search(&gid).is_ok()
    }

    pub fn allows_mode(&self, mode: u32, owner: u32, group: u32, mask: u32) -> bool {
        if self.fsuid == 0 {
            return mask & 1 == 0 || mode & 0o170000 != 0o100000 || mode & 0o111 != 0;
        }
        let shift = if self.fsuid == owner { 6 } else if self.in_group(group) { 3 } else { 0 };
        (mode >> shift) & mask == mask
    }

    /// 全 0：内核线程、init 和"没有 `setuid` 过的普通进程"都是这个。
    pub fn root() -> Self {
        Self {
            uid: 0,
            euid: 0,
            suid: 0,
            gid: 0,
            egid: 0,
            sgid: 0,
            fsuid: 0,
            fsgid: 0,
            groups: Arc::new(alloc::vec![0]),
            capabilities: Capabilities::root(),
        }
    }

    pub fn is_root(&self) -> bool {
        self.euid == 0
    }



    /// Apply capability fixups after a real/effective/saved UID transition.
    pub(crate) fn fixup_uid_capabilities(&mut self, previous: &Self) {
        if self.capabilities.securebits & SECURE_NO_SETUID_FIXUP != 0 {
            return;
        }
        let had_root = [previous.uid, previous.euid, previous.suid].contains(&0);
        let has_root = [self.uid, self.euid, self.suid].contains(&0);
        if had_root && !has_root && !self.capabilities.keep_caps() {
            self.capabilities.permitted = 0;
            self.capabilities.effective = 0;
        }
        match (previous.euid == 0, self.euid == 0) {
            (true, false) => self.capabilities.effective = 0,
            (false, true) => self.capabilities.effective = self.capabilities.permitted,
            _ => {}
        }
    }

    pub(crate) fn set_fsuid(&mut self, uid: u32) {
        if self.capabilities.securebits & SECURE_NO_SETUID_FIXUP == 0 {
            match (self.fsuid == 0, uid == 0) {
                (true, false) => self.capabilities.effective &= !CAP_FS_MASK,
                (false, true) => {
                    self.capabilities.effective |= self.capabilities.permitted & CAP_FS_MASK;
                }
                _ => {}
            }
        }
        self.fsuid = uid;
    }

    fn for_exec(&self) -> Self {
        let mut next = self.clone();
        next.suid = next.euid;
        next.fsuid = next.euid;
        next.sgid = next.egid;
        next.fsgid = next.egid;
        let caps = &mut next.capabilities;
        caps.securebits &= !SECURE_KEEP_CAPS;
        // Plain images cannot grant new authority in this runtime. Linux's
        // legacy root exec may refill sets from the bounding mask; ours only
        // reduces authority until the full privileged-exec model is available.
        if caps.securebits & SECURE_NOROOT != 0 || (next.uid != 0 && next.euid != 0) {
            caps.permitted = 0;
        } else {
            caps.permitted &= caps.bounding;
        }
        caps.effective &= if next.euid == 0 { caps.permitted } else { 0 };
        next
    }

    /// `setuid(2)`：有 CAP_SETUID 可以改三个 ID；否则只能设成已有的
    /// `uid`/`euid`/`suid` 之一。
    pub fn set_uid(&mut self, uid: u32) -> Result<(), ()> {
        if self.capabilities.has(CAP_SETUID) {
            self.uid = uid;
            self.euid = uid;
            self.suid = uid;
            self.fsuid = uid;
            Ok(())
        } else if uid == self.uid || uid == self.suid || uid == self.euid {
            self.euid = uid;
            self.fsuid = uid;
            Ok(())
        } else {
            Err(())
        }
    }

    /// `seteuid(2)`：非 root 只能切回 `uid`/`suid`。
    pub fn set_euid(&mut self, euid: u32) -> Result<(), ()> {
        if self.capabilities.has(CAP_SETUID) || [self.uid, self.euid, self.suid].contains(&euid) {
            self.euid = euid;
            self.fsuid = euid;
            Ok(())
        } else {
            Err(())
        }
    }

    pub fn set_reuid(&mut self, ruid: u32, euid: u32) -> Result<(), ()> {
        [self.uid, self.euid, self.suid] = update_real_effective(
            self.capabilities.has(CAP_SETUID), [self.uid, self.euid, self.suid], ruid, euid,
        )?;
        self.fsuid = self.euid;
        Ok(())
    }

    /// `setresuid(2)`：三个 ID 一起设，非 root 的每个新值都必须落在
    /// `{uid, euid, suid}` 里。
    pub fn set_resuid(&mut self, ruid: u32, euid: u32, suid: u32) -> Result<(), ()> {
        let allowed = |v: u32| v == u32::MAX || v == self.uid || v == self.euid || v == self.suid;
        if !self.capabilities.has(CAP_SETUID) && !(allowed(ruid) && allowed(euid) && allowed(suid)) {
            return Err(());
        }
        if ruid != u32::MAX {
            self.uid = ruid;
        }
        if euid != u32::MAX {
            self.euid = euid;
            self.fsuid = euid;
        }
        if suid != u32::MAX {
            self.suid = suid;
        }
        Ok(())
    }

    pub fn set_gid(&mut self, gid: u32) -> Result<(), ()> {
        if self.capabilities.has(CAP_SETGID) {
            self.gid = gid;
            self.egid = gid;
            self.sgid = gid;
            self.fsgid = gid;
            Ok(())
        } else if gid == self.gid || gid == self.sgid || gid == self.egid {
            self.egid = gid;
            self.fsgid = gid;
            Ok(())
        } else {
            Err(())
        }
    }

    pub fn set_egid(&mut self, egid: u32) -> Result<(), ()> {
        if self.capabilities.has(CAP_SETGID) || [self.gid, self.egid, self.sgid].contains(&egid) {
            self.egid = egid;
            self.fsgid = egid;
            Ok(())
        } else {
            Err(())
        }
    }

    pub fn set_regid(&mut self, rgid: u32, egid: u32) -> Result<(), ()> {
        [self.gid, self.egid, self.sgid] = update_real_effective(
            self.capabilities.has(CAP_SETGID), [self.gid, self.egid, self.sgid], rgid, egid,
        )?;
        self.fsgid = self.egid;
        Ok(())
    }

    pub fn set_resgid(&mut self, rgid: u32, egid: u32, sgid: u32) -> Result<(), ()> {
        let allowed = |v: u32| v == u32::MAX || v == self.gid || v == self.egid || v == self.sgid;
        if !self.capabilities.has(CAP_SETGID) && !(allowed(rgid) && allowed(egid) && allowed(sgid)) {
            return Err(());
        }
        if rgid != u32::MAX {
            self.gid = rgid;
        }
        if egid != u32::MAX {
            self.egid = egid;
            self.fsgid = egid;
        }
        if sgid != u32::MAX {
            self.sgid = sgid;
        }
        Ok(())
    }
}

// ============================================================
// 资源限制（rlimits）
// ============================================================

/// `RLIM_INFINITY`。
pub const RLIM_INFINITY: u64 = u64::MAX;
/// 资源种类数：Linux RISC-V 上是 16（0..=15）。
pub const RLIMIT_COUNT: usize = 16;

pub const RLIMIT_CPU: usize = 0;
pub const RLIMIT_FSIZE: usize = 1;
pub const RLIMIT_DATA: usize = 2;
pub const RLIMIT_STACK: usize = 3;
pub const RLIMIT_CORE: usize = 4;
pub const RLIMIT_RSS: usize = 5;
pub const RLIMIT_NPROC: usize = 6;
pub const RLIMIT_NOFILE: usize = 7;
pub const RLIMIT_MEMLOCK: usize = 8;
pub const RLIMIT_AS: usize = 9;
pub const RLIMIT_LOCKS: usize = 10;
pub const RLIMIT_SIGPENDING: usize = 11;
pub const RLIMIT_MSGQUEUE: usize = 12;
pub const RLIMIT_NICE: usize = 13;
pub const RLIMIT_RTPRIO: usize = 14;
pub const RLIMIT_RTTIME: usize = 15;

/// 一条限制：软限制 + 硬限制（单位由资源种类决定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rlimit {
    pub cur: u64,
    pub max: u64,
}

impl Rlimit {
    pub const fn new(cur: u64, max: u64) -> Self {
        Self { cur, max }
    }

    pub const fn infinity() -> Self {
        Self { cur: RLIM_INFINITY, max: RLIM_INFINITY }
    }
}

/// 一个进程的整张 rlimit 表。
///
/// 默认值与 Linux 接近：`NOFILE` 跟 [`crate::process::MAX_FD`] 对齐，
/// `NPROC`/`SIGPENDING` 给一个有限值（否则"限制"永远不触发，就等于没有），
/// 其余是无穷。
#[derive(Debug, Clone, Copy)]
pub struct Rlimits {
    pub limits: [Rlimit; RLIMIT_COUNT],
}

impl Rlimits {
    pub const fn new() -> Self {
        let mut limits = [Rlimit::infinity(); RLIMIT_COUNT];
        limits[RLIMIT_CPU] = Rlimit::new(RLIM_INFINITY, RLIM_INFINITY);
        limits[RLIMIT_NPROC] = Rlimit::new(1024, 1024);
        limits[RLIMIT_NOFILE] = Rlimit::new(crate::process::MAX_FD as u64, crate::process::MAX_FD as u64);
        limits[RLIMIT_SIGPENDING] = Rlimit::new(256, 256);
        limits[RLIMIT_NICE] = Rlimit::new(0, 0);
        limits[RLIMIT_RTPRIO] = Rlimit::new(0, 0);
        Self { limits }
    }

    pub fn get(&self, resource: usize) -> Option<Rlimit> {
        self.limits.get(resource).copied()
    }

    /// `prlimit64` / `setrlimit` 的公共校验：
    ///
    /// * 非 root 只能**降低**硬限制（`max`）；
    /// * 新软限制不能超过新硬限制。
    pub fn set(&mut self, resource: usize, new: Rlimit, is_root: bool) -> Result<(), ()> {
        if resource >= RLIMIT_COUNT {
            return Err(());
        }
        let old = self.limits[resource];
        if !is_root && new.max > old.max {
            return Err(());
        }
        if new.cur > new.max {
            return Err(());
        }
        self.limits[resource] = new;
        Ok(())
    }

    /// 把 `cur` 换成更小的值（`prlimit64` 只放宽软限制时用）。
    pub fn set_cur(&mut self, resource: usize, cur: u64) -> bool {
        match self.limits.get_mut(resource) {
            Some(l) if cur <= l.max => {
                l.cur = cur;
                true
            }
            _ => false,
        }
    }

    /// 该资源是否还有配额（`used < cur`）。
    pub fn allows(&self, resource: usize, used: u64) -> bool {
        match self.limits.get(resource) {
            Some(l) => l.cur == RLIM_INFINITY || used < l.cur,
            None => true,
        }
    }
}


// ============================================================
// 会话与控制终端
// ============================================================

/// 控制终端（Controlling Terminal）的实体表示。
///
/// 之前 `sid` 只是一个数字，没有地方记"这个会话挂在哪个 tty 上、前台是哪个
/// 进程组"，于是两条 Linux 语义都做不出来：
///
/// * `tcsetpgrp(3)` / `TIOCSPGRP` 改前台进程组；
/// * **会话首进程退出时，内核给前台进程组发 `SIGHUP`**（这是 `nohup` 和
///   "关掉终端，shell 里的作业全被杀"的机制来源）。
///
/// 现在把这三件事放进一个实体：
///
/// ```text
/// Session { sid, ctty, foreground }
///     ctty       = Some(设备号)  时表示这个会话有控制终端
///     foreground = 前台进程组 pgid，SIGHUP/SIGINT 发给它
/// ```
///
/// 设备号只做标识用（本项目没有真正的 tty 驱动，终端 I/O 还是 stdin/stdout），
/// 但"锚点"这一层是完整的：`setsid()` 建会话、`TIOCSCTTY` 绑定终端、
/// `TIOCSPGRP` 改前台组、首进程退出触发 `SIGHUP` 都能闭环。
#[derive(Debug, Clone, Copy)]
pub struct Session {
    pub sid: usize,
    /// 控制终端的设备标识；`None` = 这个会话没有控制终端。
    pub ctty: Option<usize>,
    /// 前台进程组（`tcgetpgrp(3)` 的返回值）。
    pub foreground: usize,
}

impl Session {
    pub fn new(sid: usize, pgid: usize) -> Self {
        Self { sid, ctty: None, foreground: pgid }
    }

    /// `setsid()` 后的新会话：还没有控制终端。
    pub fn detached(sid: usize, pgid: usize) -> Self {
        Self { sid, ctty: None, foreground: pgid }
    }

    pub fn has_ctty(&self) -> bool {
        self.ctty.is_some()
    }

    pub fn attach(&mut self, dev: usize) {
        self.ctty = Some(dev);
    }

    pub fn detach(&mut self) {
        self.ctty = None;
        self.foreground = 0;
    }
}

// ============================================================
// 实时信号队列
// ============================================================

/// 单个待处理信号的载荷（`siginfo_t` 的内核侧子集）。
///
/// 标准信号（1..=31）只需要"有没有"这一位，所以仍然用 `SigSet` 位图；
/// 实时信号（`SIGRTMIN..=SIGRTMAX`）必须**排队**，否则
/// `sigqueue(p, SIGRTMIN, {.sival_int = i})` 连发 100 次只会收到 1 次，
/// `si_value` 也会丢。这就是 [`RtQueue`] 存在的理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigInfo {
    pub signo: i32,
    /// `si_code`：`SI_USER`(0) / `SI_QUEUE`(-1) / `SI_TKILL`(-6) 等。
    pub code: i32,
    /// `sigval`：`rt_sigqueueinfo` 携带的用户数据。
    pub value: usize,
    /// 发送者 PID（`SI_QUEUE`/`SI_USER` 时有意义）。
    pub pid: i32,
    /// 发送者 uid。
    pub uid: u32,
}

impl SigInfo {
    pub const SI_USER: i32 = 0;
    pub const SI_QUEUE: i32 = -1;
    pub const SI_TKILL: i32 = -6;

    pub fn new(signo: i32, code: i32, value: usize, pid: i32, uid: u32) -> Self {
        Self { signo, code, value, pid, uid }
    }

    /// `kill(2)` / `raise(3)` 产生的信号。
    pub fn user(signo: i32, pid: i32, uid: u32) -> Self {
        Self::new(signo, Self::SI_USER, 0, pid, uid)
    }

    /// `sigqueue(3)` / `rt_sigqueueinfo(2)` 产生的信号。
    pub fn queued(signo: i32, value: usize, pid: i32, uid: u32) -> Self {
        Self::new(signo, Self::SI_QUEUE, value, pid, uid)
    }
}

/// One charge belongs to the receiver's real UID at enqueue time. Its
/// lifetime ends on consumption, disposition change, or task/group exit.
static SIGNAL_CHARGES: Mutex<BTreeMap<u32, u64>> = Mutex::new(BTreeMap::new());

pub fn pending_for_uid(uid: u32) -> u64 {
    SIGNAL_CHARGES.lock().get(&uid).copied().unwrap_or(0)
}

#[derive(Debug)]
struct QueuedSignal {
    info: SigInfo,
    uid: u32,
}

impl Drop for QueuedSignal {
    fn drop(&mut self) {
        let mut counts = SIGNAL_CHARGES.lock();
        if let Some(n) = counts.get_mut(&self.uid) {
            *n -= 1;
            if *n == 0 { counts.remove(&self.uid); }
        }
    }
}

/// Private (thread-directed) or shared (process-directed) pending signals.
#[derive(Debug, Default)]
pub struct RtQueue {
    entries: VecDeque<QueuedSignal>,
    bits: u64,
}

impl RtQueue {
    pub const fn new() -> Self {
        Self { entries: VecDeque::new(), bits: 0 }
    }

    pub fn bits(&self) -> u64 { self.bits }

    pub fn enqueue(&mut self, info: SigInfo, uid: u32, limit: u64) -> axerrno::AxResult<()> {
        let bit = 1u64 << (info.signo - 1);
        if info.signo < 32 && self.bits & bit != 0 { return Ok(()); }
        let mut counts = SIGNAL_CHARGES.lock();
        let count = counts.get(&uid).copied().unwrap_or(0);
        if count < limit && self.entries.try_reserve(1).is_ok() {
            counts.insert(uid, count + 1);
            self.entries.push_back(QueuedSignal { info, uid });
        } else if info.signo >= 32 && info.code != SigInfo::SI_USER {
            return Err(axerrno::AxError::WouldBlock);
        }
        // kill(2) and standard signals can set the bit without an allocation.
        self.bits |= bit;
        Ok(())
    }

    pub fn take(&mut self, signo: i32) -> Option<SigInfo> {
        let bit = 1u64 << (signo - 1);
        if self.bits & bit == 0 { return None; }
        let item = self.entries.iter().position(|e| e.info.signo == signo)
            .and_then(|index| self.entries.remove(index));
        if !self.entries.iter().any(|e| e.info.signo == signo) {
            self.bits &= !bit;
        }
        Some(item.map(|e| e.info).unwrap_or_else(|| SigInfo::user(signo, 0, 0)))
    }

    pub fn clear(&mut self, signo: i32) {
        self.entries.retain(|e| e.info.signo != signo);
        self.bits &= !(1u64 << (signo - 1));
    }
}

// ============================================================
// ptrace 状态
// ============================================================

pub const PTRACE_TRACEME: usize = 0;
pub const PTRACE_PEEKTEXT: usize = 1;
pub const PTRACE_PEEKDATA: usize = 2;
pub const PTRACE_PEEKUSER: usize = 3;
pub const PTRACE_POKETEXT: usize = 4;
pub const PTRACE_POKEDATA: usize = 5;
pub const PTRACE_POKEUSER: usize = 6;
pub const PTRACE_CONT: usize = 7;
pub const PTRACE_KILL: usize = 8;
pub const PTRACE_SINGLESTEP: usize = 9;
pub const PTRACE_GETREGS: usize = 12;
pub const PTRACE_SETREGS: usize = 13;
pub const PTRACE_ATTACH: usize = 16;
pub const PTRACE_DETACH: usize = 17;
pub const PTRACE_SYSCALL: usize = 24;
pub const PTRACE_GETREGSET: usize = 0x4204;
pub const PTRACE_SETREGSET: usize = 0x4205;
pub const PTRACE_GETSIGINFO: usize = 0x4202;
pub const PTRACE_SETSIGINFO: usize = 0x4203;
pub const PTRACE_SETOPTIONS: usize = 0x4200;
pub const PTRACE_GETEVENTMSG: usize = 0x4201;

/// 被追踪进程"上一次停在哪里"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceStop {
    /// 没停。
    None,
    /// 因收到信号 `usize` 而停（`PTRACE_ATTACH` 用 `SIGSTOP`）。
    Signal(usize),
    /// `PTRACE_SYSCALL` 的 syscall 入口/出口停。
    Syscall,
}

/// 一个进程的 ptrace 状态（被追踪侧）。
#[derive(Debug, Clone, Copy)]
pub struct Ptrace {
    /// 追踪者 PID；`None` 表示没被追踪。
    pub tracer: Option<usize>,
    /// `PTRACE_SETOPTIONS` 的位（只记录，不改变行为）。
    pub options: u32,
    /// 当前停机原因。
    pub stop: TraceStop,
    /// 停机时"顺便报告"的信号号（`0` = 只报停机）。
    pub stop_signal: usize,
    /// Dequeued signal held across a delivery-stop, until the tracer resumes it.
    pub delivery: Option<SigInfo>,
    /// Signal selected by the tracer for this return to userspace.
    pub resume_signal: usize,
    /// 上一次系统调用号（`PTRACE_SYSCALL` 的出口停要用）。
    pub last_syscall: isize,
    /// `true` = 下一次 trap 是 syscall 出口。
    pub in_syscall: bool,
}

impl Ptrace {
    pub const fn new() -> Self {
        Self {
            tracer: None,
            options: 0,
            stop: TraceStop::None,
            stop_signal: 0,
            delivery: None,
            resume_signal: 0,
            last_syscall: -1,
            in_syscall: false,
        }
    }

    pub fn is_traced(&self) -> bool {
        self.tracer.is_some()
    }

    pub fn observes_signal_delivery(&self) -> bool {
        cfg!(target_arch = "riscv64") && self.is_traced()
    }

    pub fn attach(&mut self, tracer: usize) {
        self.tracer = Some(tracer);
        self.stop = TraceStop::Signal(super::task::SIGSTOP);
        self.stop_signal = super::task::SIGSTOP;
    }

    pub fn detach(&mut self) -> Option<usize> {
        let prev = self.tracer.take();
        self.stop = TraceStop::None;
        self.stop_signal = 0;
        prev
    }

    pub fn cont(&mut self) {
        self.stop = TraceStop::None;
        self.stop_signal = 0;
    }
}

/// "本进程该不该停"的判定结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopKind {
    /// 继续跑。
    Run,
    /// 收到停止信号：挂起，父进程可用 `wait4(WUNTRACED)` 收到。
    Stopped(usize),
    /// 有一个待报告的 `SIGCONT`（`wait4(WCONTINUED)`）。
    Continued,
}

// ============================================================
// 挂在 PCB 上的"进程模型"状态包
// ============================================================

#[derive(Clone, Copy, Debug, Default)]
pub struct SchedSettings {
    pub policy: usize,
    pub priority: u8,
    pub reset_on_fork: bool,
}

impl SchedSettings {
    pub fn class(self) -> axtask::TaskPolicy {
        match self.policy {
            1 => axtask::TaskPolicy::Fifo(self.priority),
            2 => axtask::TaskPolicy::RoundRobin(self.priority),
            5 => axtask::TaskPolicy::Idle,
            _ => axtask::TaskPolicy::Fair,
        }
    }

    fn for_child(self) -> Self {
        if self.reset_on_fork && matches!(self.policy, 1 | 2) { return Self::default(); }
        Self { reset_on_fork: false, ..self }
    }
}

/// The names returned by uname are shared by members of one UTS namespace.
#[derive(Clone, Debug)]
pub struct UtsNames {
    pub nodename: [u8; 65],
    pub domainname: [u8; 65],
}

impl UtsNames {
    fn initial() -> Arc<Mutex<Self>> {
        static INITIAL: Mutex<Option<Arc<Mutex<UtsNames>>>> = Mutex::new(None);
        INITIAL.lock().get_or_insert_with(|| {
            let mut nodename = [0; 65];
            nodename[..6].copy_from_slice(b"oscomp");
            Arc::new(Mutex::new(Self { nodename, domainname: [0; 65] }))
        }).clone()
    }
}

/// 一个进程（线程）的全部"模型侧"状态。
///
/// 单独打包成一个结构而不是把十几个字段摊进 [`crate::process::ProcessControlBlock`]，
/// 是为了让 PCB 的构造点（`create_init_process`、`fork`、`clone`、
/// `test_elf_runner` 共四处）只需多写一行 `model: Default::default()`，
/// 而新增的每个维度都落在这里，互不干扰。
#[derive(Debug)]
pub struct ProcModel {
    // ---- 维度一：实体 ----
    /// 凭证（`getuid` 家族、信号权限、execve 的 setuid 位）。
    pub cred: Cred,
    pub uts: Arc<Mutex<UtsNames>>,
    /// 资源限制（`prlimit64`，并真正参与 `fork`/`open` 的判定）。
    pub rlimits: Arc<Mutex<Rlimits>>,
    /// 所属会话（含**控制终端**与前台进程组）。同一会话的进程共享这个 `Arc`。
    pub session: Arc<Mutex<Session>>,
    /// Suite runner that started this process tree, including detached daemons.
    pub suite_root: Option<usize>,
    /// Per-thread name set by prctl or the latest exec.
    pub task_comm: Option<[u8; crate::process::TASK_COMM_LEN]>,
    pub timer_slack_ns: usize,
    pub default_timer_slack_ns: usize,
    /// `nice` 值（-20..=19）。只做记账与上报，不改变 axtask 的调度。
    pub nice: i32,
    pub scheduling: SchedSettings,
    pub task_ref: axtask::WeakTaskRef,
    /// `prctl(PR_SET_DUMPABLE)`：影响 `/proc/<pid>` 的可读性，本项目只记录。
    pub dumpable: Arc<core::sync::atomic::AtomicBool>,
    /// `prctl(PR_SET_PDEATHSIG)`：父进程退出时给自己发的信号。
    pub pdeath_signal: usize,

    // ---- 维度二：状态机 ----
    /// 停止信号（`SIGSTOP`/`SIGTSTP`/`SIGTTIN`/`SIGTTOU`）；`0` = 正在运行。
    pub stop_signal: usize,
    /// 待报告的 `SIGCONT` 次数（`wait4(WCONTINUED)` 消费）。
    pub continue_events: u64,
    /// 本次停机是否已经由 `wait4(WUNTRACED)` 报告过。
    ///
    /// 停机状态会一直保持到 `SIGCONT`，但"停下来了"这个事件只报告一次 ——
    /// 这就是为什么不能简单地用 `stop_signal != 0` 当报告条件。
    pub stop_reported: bool,
    /// ptrace 停机状态。
    pub ptrace: Ptrace,

    // ---- 维度三：资源 ----
    /// 用户态 CPU tick 数（100 Hz，由 trap 路径累加）。
    pub utime_ticks: u64,
    /// 内核态 CPU tick 数。
    pub stime_ticks: u64,
    /// 创建时刻（`monotonic_time` 的 tick，`/proc/<pid>/stat` 的 starttime）。
    pub start_ticks: u64,
    /// 实时信号队列（`sigqueue` 的载荷；标准信号仍用 `SigSet` 位图）。
    pub rt_pending: Arc<Mutex<RtQueue>>,
}

impl Default for ProcModel {
    fn default() -> Self {
        Self {
            cred: Cred::root(),
            uts: UtsNames::initial(),
            stop_reported: false,
            rlimits: Arc::new(Mutex::new(Rlimits::new())),
            session: Arc::new(Mutex::new(Session::new(0, 0))),
            suite_root: None,
            task_comm: None,
            timer_slack_ns: 50_000,
            default_timer_slack_ns: 50_000,
            nice: 0,
            scheduling: SchedSettings::default(),
            task_ref: axtask::WeakTaskRef::new(),
            dumpable: Arc::new(core::sync::atomic::AtomicBool::new(true)),
            pdeath_signal: 0,
            stop_signal: 0,
            continue_events: 0,
            ptrace: Ptrace::new(),
            utime_ticks: 0,
            stime_ticks: 0,
            start_ticks: 0,
            rt_pending: Arc::new(Mutex::new(RtQueue::new())),
        }
    }
}

impl ProcModel {
    /// 全新进程的模型状态：root 凭证、默认 rlimit、指定会话。
    pub fn fresh(sid: usize, pgid: usize, start_ticks: u64) -> Self {
        let mut m = Self::default();
        m.session = Arc::new(Mutex::new(Session::new(sid, pgid)));
        m.start_ticks = start_ticks;
        m
    }

    /// `fork`/`clone` 的复制规则：
    ///
    /// * 凭证、rlimit、nice、dumpable 和线程名继承，父进程死亡信号清空；
    /// * 会话 **共享** `Arc`（同一会话的 ctty 与前台组必须看到同一份数据）；
    /// * 实时信号队列新建（pending 信号不继承，Linux 语义）；
    /// * 停机/ptrace 状态清空（子进程不是被追踪者，除非显式 `PTRACE_TRACEME`）。
    pub fn fork_copy(&self, share_limits: bool, new_uts: bool) -> Self {
        Self {
            cred: self.cred.clone(),
            uts: if new_uts { Arc::new(Mutex::new(self.uts.lock().clone())) } else { self.uts.clone() },
            stop_reported: false,
            rlimits: if share_limits { self.rlimits.clone() } else { Arc::new(Mutex::new(*self.rlimits.lock())) },
            session: self.session.clone(),
            suite_root: self.suite_root,
            task_comm: self.task_comm,
            timer_slack_ns: self.timer_slack_ns,
            default_timer_slack_ns: self.timer_slack_ns,
            nice: if self.scheduling.reset_on_fork { self.nice.max(0) } else { self.nice },
            scheduling: self.scheduling.for_child(),
            task_ref: axtask::WeakTaskRef::new(),
            dumpable: Arc::new(core::sync::atomic::AtomicBool::new(self.dumpable.load(core::sync::atomic::Ordering::Acquire))),
            pdeath_signal: 0,
            stop_signal: 0,
            continue_events: 0,
            ptrace: Ptrace::new(),
            utime_ticks: 0,
            stime_ticks: 0,
            start_ticks: 0,
            rt_pending: Arc::new(Mutex::new(RtQueue::new())),
        }
    }

    /// `execve` 保留什么：凭证、rlimit、会话、nice、subreaper 都保留；
    /// 停机状态与 ptrace 追踪关系保留（`PTRACE_TRACEME` 之后 exec 仍然被追踪，
    /// 这正是"追踪器能看到 exec 后的 SIGTRAP"的基础）。
    pub fn exec_keep(&self) -> Self {
        Self {
            cred: self.cred.for_exec(),
            uts: self.uts.clone(),
            stop_reported: false,
            rlimits: self.rlimits.clone(),
            session: self.session.clone(),
            suite_root: self.suite_root,
            task_comm: None,
            timer_slack_ns: self.timer_slack_ns,
            default_timer_slack_ns: self.default_timer_slack_ns,
            nice: self.nice,
            scheduling: self.scheduling,
            task_ref: self.task_ref.clone(),
            dumpable: Arc::new(core::sync::atomic::AtomicBool::new(self.dumpable.load(core::sync::atomic::Ordering::Acquire))),
            pdeath_signal: self.pdeath_signal,
            stop_signal: 0,
            continue_events: 0,
            ptrace: self.ptrace,
            utime_ticks: self.utime_ticks,
            stime_ticks: self.stime_ticks,
            start_ticks: self.start_ticks,
            rt_pending: self.rt_pending.clone(),
        }
    }
}

