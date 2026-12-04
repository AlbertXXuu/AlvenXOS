//! 阶段 8: a tiny synthetic `procfs`.
//!
//! The runner has no VFS-level procfs: paths are resolved by [`crate::memfs`]
//! and file contents come from the ext4 image or the RAM overlay. `/proc` is
//! therefore *synthesized on demand* from the caller's PCB, right where the
//! syscalls already hold it:
//!
//! | path | content |
//! |------|---------|
//! | `/proc/self/exe` | `readlink()` target -- handled in `sys_readlinkat` |
//! | `/proc/self/cmdline` | `argv`, NUL separated (Linux format) |
//! | `/proc/self/comm` | the program name, one line |
//! | `/proc/self/stat` | the 52 fields of `proc(5)`, mostly zeros |
//! | `/proc/self/status` | the `key:<tab>value` lines programs usually grep |
//! | `/proc/mounts`, `/proc/self/mounts` | live filesystem mount table |
//! | `/proc/meminfo` | system-wide memory figures (from the allocator) |
//! | `/proc/devices` | 阶段 8：字符/块/网络设备注册表（见 [`crate::drivers`]） |
//! | `/proc/interrupts` | 阶段 8：中断源与触发次数（[`crate::drivers::irqstat`]） |
//! | `/proc`, `/proc/self`, `/proc/thread-self`, `/proc/<tgid>` | directories |
//!
//! Numeric process directories expose public statistics through `/proc/<pid>/stat`.
//! Other per-process files are limited to the caller. Everything is read-only.
//!
//! The helpers take the already-locked [`ProcessControlBlock`] on purpose: the
//! syscall layer holds that lock anyway, and taking it again here would
//! deadlock against a non-reentrant mutex.

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use axstd::sync::MutexGuard;

use crate::process::ProcessControlBlock;

/// Take a coherent VMA snapshot for one open file description. Generating
/// it on every short read would move line boundaries under the shared cursor.
pub fn is_pagemap(guard: &MutexGuard<'_, ProcessControlBlock>, path: &str) -> bool {
    matches!(split(guard, path), Some(("pagemap", _)))
}

pub fn mapping_snapshot(guard: &MutexGuard<'_, ProcessControlBlock>, path: &str)
    -> axerrno::AxResult<Option<alloc::sync::Arc<Vec<u8>>>>
{
    use axhal::paging::MappingFlags as F;
    use memory_addr::MemoryAddr;
    use crate::process::layout;
    use core::fmt::Write;
    let detailed = match split(guard, path) {
        Some(("smaps", _)) => true,
        Some(("maps", _)) => false,
        _ => return Ok(None),
    };
    let mut out = String::new();
    for area in guard.aspace.lock().mapping_stats()? {
        let start = area.start.as_usize();
        let end = area.end.as_usize();
        let (offset, (major, minor), ino, name) = if let Some(file) = &area.file {
            (file.offset + (area.start - file.base), file.device, file.inode, file.path.as_str())
        } else if area.shared {
            // Anonymous shared memory has its own shmem identity.
            (0, (0, 1), 0, "")
        } else {
            let name = if area.start >= guard.heap_base && area.start < guard.brk.align_up_4k() {
                "[heap]"
            } else if area.start >= guard.user_stack_base && area.start < guard.user_stack_base + guard.user_stack_size {
                "[stack]"
            } else if area.start == layout::sigtrampoline() { "[sigpage]" } else { "" };
            (0, (0, 0), 0, name)
        };
        let perm = |flag, ch| if area.flags.contains(flag) { ch } else { '-' };
        let _ = writeln!(out, "{start:08x}-{end:08x} {}{}{}{} {offset:08x} {major:02x}:{minor:02x} {ino} {}",
            perm(F::READ, 'r'), perm(F::WRITE, 'w'), perm(F::EXECUTE, 'x'),
            if area.shared { 's' } else { 'p' }, name.replace('\n', "\\012"));
        if !detailed { continue; }
        let _ = writeln!(out, "Size: {} kB\nRss: {} kB\nLocked: {} kB",
            (end - start) / 1024, area.resident * 4, area.locked * 4);
        if let Some(pages) = area.private_dirty { let _ = writeln!(out, "Private_Dirty: {} kB", pages * 4); }
        if let Some(pages) = area.shared_dirty { let _ = writeln!(out, "Shared_Dirty: {} kB", pages * 4); }
    }
    Ok(Some(alloc::sync::Arc::new(out.into_bytes())))
}

/// What a `/proc` path names.
pub struct ProcEntry {
    /// `true` for `/proc`, `/proc/self`, ... , `false` for the files.
    pub is_dir: bool,
    /// File size in bytes (`512` for a directory, like the other pseudo dirs).
    pub size: u64,
}

/// Splits a `/proc` path into (name, is_thread_self), or `None` when the path
/// does not name the calling process.
///
/// `"self"` means the process (`tgid`), `"thread-self"` the calling thread, and
/// a numeric component is accepted only when it is our own `tgid`.
fn split<'a>(
    guard: &MutexGuard<'_, ProcessControlBlock>,
    path: &'a str,
) -> Option<(&'a str, bool)> {
    let rest = path.strip_prefix("/proc/")?;
    // `/proc/self` has no trailing component: `name` is empty, which the callers
    // treat as "the directory itself".
    let (dir, name) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    let (own, is_thread) = match dir {
        "self" => (true, false),
        "thread-self" => (true, true),
        other => (other == guard.tgid.to_string(), false),
    };
    if !own {
        return None;
    }
    Some((name, is_thread))
}

/// Parse a numeric directory or public process metadata file for another leader.
fn other_entry<'a>(guard: &ProcessControlBlock, path: &'a str) -> Option<(usize, &'a str)> {
    let rest = path.strip_prefix("/proc/")?;
    let (component, name) = rest.split_once('/').unwrap_or((rest, ""));
    let pid = component.parse::<usize>().ok()?;
    if pid == guard.tgid || component != pid.to_string() || !matches!(name, "" | "stat" | "comm") {
        return None;
    }
    Some((pid, name))
}

fn comm_len(name: &[u8]) -> usize {
    name.iter().position(|&byte| byte == 0).unwrap_or(name.len())
}

fn comm_content(pcb: &ProcessControlBlock) -> Vec<u8> {
    let name = pcb.task_comm();
    let mut bytes = name[..comm_len(&name)].to_vec();
    bytes.push(b'\n');
    bytes
}

fn same_group_task(guard: &MutexGuard<'_, ProcessControlBlock>, path: &str) -> Option<usize> {
    let (name, _) = split(guard, path)?;
    let task_id: usize = name.strip_prefix("task/")?.parse().ok()?;
    guard.thread_group.lock().threads.contains(&task_id).then_some(task_id)
}

/// `true` when `path` is the `/proc/<self>/exe` magic symlink of the caller.
///
/// The link target is the executable path, which the syscall layer already
/// reports (`exe_path` on the PCB), so this module itself never serves it.
pub fn is_self_exe(guard: &MutexGuard<'_, ProcessControlBlock>, path: &str) -> bool {
    matches!(split(guard, path), Some(("exe", _)))
}

/// All three process aliases enumerate the caller's actual shared file table.
pub fn is_fd_dir(guard: &MutexGuard<'_, ProcessControlBlock>, path: &str) -> bool {
    matches!(split(guard, path), Some(("fd", _)))
}

pub fn fd_number(guard: &MutexGuard<'_, ProcessControlBlock>, path: &str) -> Option<usize> {
    let (name, _) = split(guard, path)?;
    let component = name.strip_prefix("fd/")?;
    let fd = component.parse::<usize>().ok()?;
    if component != fd.to_string() { return None; }
    Some(fd)
}

pub fn fd_link(guard: &MutexGuard<'_, ProcessControlBlock>, path: &str) -> Option<Vec<u8>> {
    let fd = fd_number(guard, path)?;
    let table = guard.fd_table.lock();
    if let Some(name) = table.get(fd).and_then(|e| e.file.as_ref()).and_then(|f| f.memfd_name()) {
        let mut target = b"/memfd:".to_vec();
        target.extend_from_slice(&name);
        target.extend_from_slice(b" (deleted)");
        return Some(target);
    }
    table.proc_link(fd).map(String::into_bytes)
}

/// 维度五：解析 `/proc/<pid>/task[/<tid>]` 的后缀。
///
/// 返回 `Some("")` 表示路径就是 `.../task` 本身，`Some(tid)` 表示某一层
/// 子目录，`None` 表示这不是 task 路径。
fn task_rest<'a>(path: &'a str) -> Option<&'a str> {
    for prefix in [
        "/proc/self/task",
        "/proc/thread-self/task",
        "/proc/1/task",
    ] {
        if let Some(rest) = path.strip_prefix(prefix) {
            if rest.is_empty() {
                return Some("");
            }
            if let Some(r) = rest.strip_prefix('/') {
                return Some(r);
            }
        }
    }
    None
}

/// Looks up `path`, reporting whether it is a directory and how big it is.
///
/// `None` means "not a file this module serves"; the caller then falls back to
/// [`crate::memfs`].
pub fn lookup(guard: &MutexGuard<'_, ProcessControlBlock>, path: &str) -> Option<ProcEntry> {
    if matches!(path,"/proc/sysvipc/sem" | "/proc/sys/kernel/sem") { return Some(ProcEntry { is_dir:false, size:0 }); }
    if let Some(is_dir) = crate::drivers::block_sysfs::is_dir(path) {
        return Some(ProcEntry { is_dir, size: if is_dir { 512 } else { 4096 } });
    }
    if path == "/proc" {
        return Some(ProcEntry { is_dir: true, size: 512 });
    }
    // `/proc/meminfo` is system-wide, not per process: it has to be handled
    // before `split()`, which only understands `/proc/<pid>/<name>`.
    if path == "/proc/meminfo" {
        return Some(ProcEntry {
            is_dir: false,
            size: meminfo().len() as u64,
        });
    }
    // 阶段 8：设备表与中断表。两者都是系统级的（不属于任何进程），大小按
    // 伪文件惯例报 0 —— 真正的内容在 `read` 时才生成。
    if matches!(path, "/proc/filesystems" | "/proc/cpuinfo" | "/proc/devices" | "/proc/interrupts" | "/proc/mounts" | "/proc/sysvipc/msg") {
        return Some(ProcEntry {
            is_dir: false,
            size: 0,
        });
    }
    if path == "/proc/sysvipc/shm" || is_writable_sysctl(path) {
        return Some(ProcEntry { is_dir: false, size: 0 });
    }
    if path.strip_suffix("/comm").and_then(|dir| same_group_task(guard, dir)).is_some() {
        return Some(ProcEntry { is_dir: false, size: 0 });
    }
    // 维度五：`/proc/sys/kernel` 目录链。
    if matches!(path, "/proc/sys" | "/proc/sys/kernel" | "/proc/sys/fs" | "/proc/sysvipc") {
        return Some(ProcEntry { is_dir: true, size: 512 });
    }
    // 维度五：`/proc/sys/kernel/pid_max`、`/proc/sys/kernel/threads-max`。
    #[cfg(target_arch = "riscv64")]
    if path == "/proc/sys/kernel/core_pattern" {
        return Some(ProcEntry { is_dir: false, size: 5 });
    }
    if matches!(path, "/proc/sys/kernel/pid_max" | "/proc/sys/kernel/threads-max" | "/proc/sys/kernel/hostname" | "/proc/sys/kernel/domainname") {
        return Some(ProcEntry { is_dir: false, size: 6 });
    }
    // 维度五：`/proc/<pid>/task` 目录与 `/proc/<pid>/task/<tid>` 子目录。
    if let Some(rest) = task_rest(path) {
        if rest.is_empty() || !rest.contains('/') {
            return Some(ProcEntry { is_dir: true, size: 512 });
        }
        return None;
    }
    if let Some((pid, name)) = other_entry(guard, path) {
        return crate::process::proc_pid_exists(pid).then_some(ProcEntry {
            is_dir: name.is_empty(),
            size: if name.is_empty() { 512 } else { 0 },
        });
    }
    if matches!(path, "/proc/sys/fs/pipe-user-pages-soft" | "/proc/sys/fs/pipe-max-size" | "/proc/sys/fs/lease-break-time") {
        return Some(ProcEntry { is_dir: false, size: 0 });
    }
    let (name, _) = split(guard, path)?;
    if name.is_empty() || name == "fd" {
        // "/proc/self", "/proc/thread-self", "/proc/<tgid>".
        return Some(ProcEntry { is_dir: true, size: 512 });
    }
    if name.contains('/') {
        return None;
    }
    match name {
        // 伪文件的大小：Linux 里 `/proc/<pid>/{stat,status,cmdline}` 的 `st_size`
        // 也是 0。这里返回 0 而不是真的去生成一份内容来数字节 —— 生成过程会
        // 去读 fd 表、信号掩码等（`FDSize`/`SigBlk`），在 `open` 的调用栈上
        // 持有 PCB 锁时调用很容易变成重入。真正的内容由 `read` 生成。
        "cmdline" | "comm" | "mounts" | "maps" | "pagemap" | "smaps" | "stat" | "status" => Some(ProcEntry {
            is_dir: false,
            size: 0,
        }),
        _ => None,
    }
}

/// `/proc/<pid>/stat` 与 `status` 里的单字母状态。
///
/// 维度二：`Stopped`/`Traced` 现在真的会出现（以前这两个状态根本不存在），
/// 所以映射必须覆盖六态，否则 `ps` 看到的永远是 `R`。
fn state_char(pcb: &ProcessControlBlock) -> char {
    use crate::process::ProcessState;
    match pcb.state {
        ProcessState::Ready | ProcessState::Running
            if pcb.model.task_ref.upgrade().is_some_and(|t| t.is_blocked()) => 'S',
        ProcessState::Ready | ProcessState::Running => 'R',
        ProcessState::Blocked => 'S',
        ProcessState::Stopped => 'T',
        ProcessState::Traced => 't',
        ProcessState::Exited => 'Z',
    }
}

/// Logical processors brought online by the HAL. On a single-hart RISC-V
/// system firmware IDs and the active translation mode describe that hart.
fn cpuinfo() -> String {
    use core::fmt::Write;
    let mut output = String::new();
    let count = axhal::cpu_num();
    for cpu in 0..count {
        let _ = writeln!(output, "processor\t: {cpu}");
        #[cfg(target_arch = "riscv64")]
        if count == 1 {
            let _ = writeln!(output, "mvendorid\t: {:#x}", sbi_rt::get_mvendorid());
            let _ = writeln!(output, "marchid\t\t: {:#x}", sbi_rt::get_marchid());
            let _ = writeln!(output, "mimpid\t\t: {:#x}", sbi_rt::get_mimpid());
            let mode = match riscv::register::satp::read().bits() >> 60 {
                8 => "sv39", 9 => "sv48", 10 => "sv57", _ => "none",
            };
            let _ = writeln!(output, "mmu\t\t: {mode}");
        }
        output.push('\n');
    }
    output
}

pub fn is_writable_sysctl(path: &str) -> bool {
    crate::sysv_shm::is_sysctl(path) || crate::sysv_msg::is_sysctl(path) || path == "/proc/sys/kernel/sem"
}

pub fn belongs_to_ipc(path: &str) -> bool {
    is_writable_sysctl(path) || matches!(path,"/proc/sysvipc/shm" | "/proc/sysvipc/msg" | "/proc/sysvipc/sem")
}

pub fn ipc_content(ns: &crate::ipc::Namespace, path: &str) -> Option<Vec<u8>> {
    if let Some(bytes) = crate::sysv_shm::proc_content(ns,path) { return Some(bytes); }
    if path == "/proc/sysvipc/sem" { return Some(crate::sysv_sem::proc_table(ns).into_bytes()); }
    if path == "/proc/sys/kernel/sem" { return Some(crate::sysv_sem::limits_text(ns).into_bytes()); }
    if path == "/proc/sysvipc/msg" { return Some(crate::sysv_msg::proc_queues(ns)); }
    crate::sysv_msg::read_sysctl(ns,path).map(|value| alloc::format!("{value}\n").into_bytes())
}

pub fn read_fd_content(entry: &crate::process::FdEntry) -> axerrno::AxResult<Option<Vec<u8>>> {
    if let Some(ns) = &entry.proc_ipc { return Ok(ipc_content(ns, &entry.path)); }
    read_content(&entry.path)
}

pub fn write_sysctl(ns: &crate::ipc::Namespace, path: &str, bytes: &[u8]) -> axerrno::AxResult {
    if path == "/proc/sys/kernel/sem" {
        crate::sysv_sem::set_limits(ns, bytes)
    } else if crate::sysv_msg::is_sysctl(path) {
        crate::sysv_msg::write_sysctl(ns, path, bytes)
    } else {
        crate::sysv_shm::write_sysctl(ns, path, bytes)
    }
}

/// Directory listing for the synthetic `/proc` directories.
pub fn entries(
    guard: &MutexGuard<'_, ProcessControlBlock>,
    path: &str,
) -> Option<Vec<(String, bool)>> {
    if let Some(entries) = crate::drivers::block_sysfs::entries(path) { return Some(entries); }
    if path == "/proc" {
        let mut names = alloc::vec![
            (String::from("self"), true),
            (String::from("sysvipc"), true),
            (String::from("thread-self"), true),
        ];
        names.extend(crate::process::proc_pids().into_iter().map(|pid| (pid.to_string(), true)));
        // System-wide files live next to the PID entries.
        names.push((String::from("cpuinfo"), false));
        names.push((String::from("meminfo"), false));
        names.push((String::from("filesystems"), false));
        names.push((String::from("mounts"), false));
        // 阶段 8：设备表（`/proc/devices`）与中断表（`/proc/interrupts`）。
        names.push((String::from("sys"), true));
        names.push((String::from("devices"), false));
        names.push((String::from("interrupts"), false));
        return Some(names);
    }
    if same_group_task(guard, path).is_some() {
        return Some(alloc::vec![(String::from("comm"), false)]);
    }
    // 维度五：`/proc/<pid>/task` 列出线程组里的每个 TID（`ps -T` 的输入）。
    if let Some(rest) = task_rest(path) {
        if rest.is_empty() {
            let group = guard.thread_group.lock();
            return Some(
                group
                    .threads
                    .iter()
                    .map(|t| (t.to_string(), true))
                    .collect(),
            );
        }
        return None;
    }
    if path == "/proc/sysvipc" {
        return Some(alloc::vec![(String::from("msg"), false), (String::from("sem"), false), (String::from("shm"), false)]);
    }
    if path == "/proc/sys" {
        return Some(alloc::vec![(String::from("kernel"), true), (String::from("fs"), true)]);
    }
    if path == "/proc/sys/fs" {
        return Some(alloc::vec![(String::from("lease-break-time"), false), (String::from("pipe-max-size"), false), (String::from("pipe-user-pages-soft"), false)]);
    }
    if path == "/proc/sys/kernel" {
        return Some(alloc::vec![
            (String::from("sem"), false),
            #[cfg(target_arch = "riscv64")]
            (String::from("core_pattern"), false),
            (String::from("msgmax"), false),
            (String::from("msgmnb"), false),
            (String::from("msgmni"), false),
            (String::from("pid_max"), false),
            (String::from("threads-max"), false),
            (String::from("shmmax"), false),
            (String::from("shmall"), false),
            (String::from("shmmni"), false),
            (String::from("hostname"), false),
            (String::from("domainname"), false),
        ]);
    }
    if let Some((pid, "")) = other_entry(guard, path) {
        return crate::process::proc_pid_exists(pid)
            .then(|| alloc::vec![(String::from("stat"), false), (String::from("comm"), false)]);
    }
    let (name, _) = split(guard, path)?;
    if name == "fd" {
        return Some(guard.fd_table.lock().open_fds().map(|fd| (fd.to_string(), false)).collect());
    }
    if !name.is_empty() {
        return None;
    }
    Some(alloc::vec![
        (String::from("fd"), true),
        (String::from("cmdline"), false),
        (String::from("comm"), false),
        // `exe` is a magic symlink; `readlink()` resolves it to the program path.
        (String::from("exe"), false),
        (String::from("mounts"), false),
        (String::from("stat"), false),
        (String::from("status"), false),
        (String::from("maps"), false),
        (String::from("pagemap"), false),
        (String::from("smaps"), false),
    ])
}

/// Drop the caller's PCB before sampling another process. Public job-control
/// and state fields stay visible even when its address fields are restricted.
pub fn read_content(path: &str) -> axerrno::AxResult<Option<Vec<u8>>> {
    if path.starts_with("/sys/") { return Ok(crate::drivers::block_sysfs::content(path)); }
    if !path.starts_with("/proc/") {
        return Ok(None);
    }
    let caller = crate::task::current_pcb();
    if let Some(dir) = path.strip_suffix("/comm") {
        let (pid, expected_group) = {
            let guard = caller.lock();
            if let Some((_, is_thread)) = split(&guard, path).filter(|(name, _)| *name == "comm") {
                (Some(if is_thread { guard.pid } else { guard.tgid }), Some(guard.tgid))
            } else if let Some(tid) = same_group_task(&guard, dir) {
                (Some(tid), Some(guard.tgid))
            } else {
                (other_entry(&guard, path).map(|(pid, _)| pid), None)
            }
        };
        if let Some(pid) = pid {
            let target = crate::process::process_manager().lock().get(pid)
                .ok_or(axerrno::AxError::NotFound)?;
            let target = target.lock();
            if expected_group.is_some_and(|tgid| target.tgid != tgid) {
                return Err(axerrno::AxError::NotFound);
            }
            return Ok(Some(comm_content(&target)));
        }
    }
    let (pid, reader) = {
        let guard = caller.lock();
        match other_entry(&guard, path) {
            Some((pid, "stat")) => (pid, guard.model.cred.clone()),
            _ => return Ok(content(&guard, path, true)),
        }
    };
    let target = crate::process::process_manager().lock().get(pid)
        .ok_or(axerrno::AxError::NotFound)?;
    let target = target.lock();
    let owner = &target.model.cred;
    let may_read_addresses = reader.fsuid == 0 || (target.model.dumpable.load(core::sync::atomic::Ordering::Acquire)
        && [owner.uid, owner.euid, owner.suid].iter().all(|&id| id == reader.fsuid)
        && [owner.gid, owner.egid, owner.sgid].iter().all(|&id| id == reader.fsgid));
    Ok(content(&target, path, may_read_addresses))
}

/// Contents of a synthetic `/proc` file.
fn content(guard: &MutexGuard<'_, ProcessControlBlock>, path: &str, read_addresses: bool) -> Option<Vec<u8>> {
    if path == "/proc/filesystems" { return Some(crate::syscall::mountable_filesystems()); }
    if let Some(bytes) = ipc_content(&guard.ipc, path) { return Some(bytes); }
    // System-wide file, not tied to a process (see `lookup()`).
    if path == "/proc/meminfo" {
        return Some(meminfo());
    }
    if path == "/proc/mounts" || matches!(split(guard, path), Some(("mounts", _))) {
        return Some(crate::memfs::mount_table().into_bytes());
    }
    // 阶段 8：设备注册表与中断计数。两者都不需要 PCB，直接由各自的模块
    // 渲染成文本（`/proc/devices`、`/proc/interrupts`）。
    if path == "/proc/cpuinfo" {
        return Some(cpuinfo().into_bytes());
    }
    if path == "/proc/devices" {
        return Some(crate::drivers::proc_devices().into_bytes());
    }
    if path == "/proc/interrupts" {
        return Some(crate::drivers::irqstat::proc_interrupts().into_bytes());
    }
    if path == "/proc/sys/fs/pipe-user-pages-soft" {
        return Some(alloc::format!("{}\n", crate::process::pipe_soft_pages()).into_bytes());
    }
    if path == "/proc/sys/fs/lease-break-time" {
        return Some(alloc::format!("{}\n", crate::file_leases::BREAK_SECONDS).into_bytes());
    }
    if path == "/proc/sys/fs/pipe-max-size" {
        return Some(alloc::format!("{}\n", crate::process::PIPE_MAX_SIZE).into_bytes());
    }
    if matches!(path, "/proc/sys/kernel/hostname" | "/proc/sys/kernel/domainname") {
        let names = guard.model.uts.lock();
        let name = if path.ends_with("/hostname") { &names.nodename } else { &names.domainname };
        let mut out = name[..name.iter().position(|b| *b == 0).unwrap_or(64)].to_vec();
        out.push(b'\n');
        return Some(out);
    }
    #[cfg(target_arch = "riscv64")]
    if path == "/proc/sys/kernel/core_pattern" { return Some(b"core\n".to_vec()); }
    if path == "/proc/sys/kernel/pid_max" || path == "/proc/sys/kernel/threads-max" {
        return Some(b"32768\n".to_vec());
    }
    if task_rest(path).is_some() {
        // `task/<tid>/...`：本实现在这里不给内容（避免跨线程取样时的锁序
        // 问题），但目录本身与 TID 列表是完整的。
        return Some(Vec::new());
    }
    let (name, is_thread) = split(guard, path)?;
    // `/proc/self` is the process, `/proc/thread-self` the calling thread: they
    // only differ in the PID field (a thread's TID instead of the TGID).
    let pid = if is_thread { guard.pid } else { guard.tgid };
    let comm = guard.task_comm();
    let name_bytes = &comm[..comm_len(&comm)];
    let mut prefix = Vec::new();
    let threads = guard.thread_group.lock().threads.len().max(1);
    let mut out = String::new();
    match name {
        "cmdline" => {
            let mut bytes = Vec::new();
            for arg in guard.argv.lock().iter() {
                bytes.extend_from_slice(arg.as_bytes());
                bytes.push(0);
            }
            // An empty command line still has to be a readable (empty) file.
            if bytes.is_empty() {
                bytes.push(0);
            }
            return Some(bytes);
        }
        "comm" => return Some(comm_content(guard)),
        "stat" => {
            // proc(5): `pid (comm) state ppid pgrp session ...`，共 52 个字段。
            //
            // 维度五：以前除身份字段外全是 0（"进程没有被观测的能力"）。
            // 现在把 PCB 上真实存在的量填进去：状态、utime/stime、nice、
            // 线程数、vsize/rss、starttime、信号掩码、stime、堆/栈边界。
            // `ps`/`top` 依赖的正是这些字段。
            let ppid = guard.ppid;
            let (pgrp, sid) = {
                let group = guard.thread_group.lock();
                (group.pgid, group.sid)
            };
            let vsize = guard
                .mmap_top
                .as_usize()
                .saturating_sub(0x1_0000)
                .max(4096);
            let rss = vsize / 4096;
            let state_ch = state_char(guard);
            let utime = guard.model.utime_ticks;
            let stime = guard.model.stime_ticks;
            let nice = guard.model.nice;
            let schedule = guard.model.scheduling;
            let starttime = guard.model.start_ticks;
            let (ctty, fg) = {
                let session = guard.model.session.lock();
                (session.ctty.unwrap_or(0), session.foreground)
            };
            let pending = guard.pending_signals.lock().bits();
            let blocked = guard.signal_mask.lock().bits();
            prefix = alloc::format!("{pid} (").into_bytes();
            prefix.extend_from_slice(name_bytes);
            out.push_str(&alloc::format!(
                ") {st} {ppid} {pgrp} {sid} {ctty} {fg} 0 0 0 0 0 \
                 {utime} {stime} 0 0 {prio} {nice} {threads} 0 {starttime} \
                 {vsize} {rss} 18446744073709551615 0 0 {stack} 0 0 {pending} \
                 {blocked} 0 0 0 0 0 17 0 {rt} {policy} 0 {heap} {brk} {heap} {args} {args} \
                 {args} {args} 0",
                st = state_ch,
                ppid = ppid,
                pgrp = pgrp,
                sid = sid,
                ctty = ctty,
                fg = fg,
                utime = utime,
                stime = stime,
                prio = if schedule.priority > 0 { -1 - i32::from(schedule.priority) } else { 20 + nice },
                rt = schedule.priority,
                policy = schedule.policy,
                nice = nice,
                threads = threads,
                starttime = starttime,
                vsize = vsize,
                rss = rss,
                stack = if read_addresses { guard.user_stack_base.as_usize() } else { 0 },
                pending = pending,
                blocked = blocked,
                heap = if read_addresses { guard.heap_base.as_usize() } else { 0 },
                brk = if read_addresses { guard.brk.as_usize() } else { 0 },
                args = if read_addresses { guard.user_stack_base.as_usize() + 0x1000 } else { 0 },
            ));
            out.push('\n');
        }
        "status" => {
            let ppid = guard.ppid;
            let (pgrp, sid) = {
                let group = guard.thread_group.lock();
                (group.pgid, group.sid)
            };
            let vsize_kb = guard
                .mmap_top
                .as_usize()
                .saturating_sub(0x1_0000)
                .max(4096)
                / 1024;
            // 维度一：身份不再是一排 0，而是 `cred` 的真实内容。
            let c = &guard.model.cred;
            let tracer = guard.model.ptrace.tracer.unwrap_or(0);
            let pending = guard.pending_signals.lock().bits();
            let blocked = guard.signal_mask.lock().bits();
            let rt_len = crate::cred::pending_for_uid(c.uid);
            let rt_limit = crate::task::pending_limit(&guard);
            let shared = guard.thread_group.lock().shared_pending.bits();
            let fd_capacity = guard.fd_table.lock().capacity();
            let (sig_ign, sig_cgt) = {
                let actions = guard.signal_actions.lock();
                let mut ig = 0u64;
                let mut cg = 0u64;
                for (i, a) in actions.iter().enumerate() {
                    if i >= 64 {
                        break;
                    }
                    if a.handler == 1 {
                        ig |= 1u64 << i;
                    } else if a.handler > 1 {
                        cg |= 1u64 << i;
                    }
                }
                (ig, cg)
            };
            let st = state_char(guard);
            prefix.extend_from_slice(b"Name:\t");
            for &byte in name_bytes {
                match byte {
                    b'\\' => prefix.extend_from_slice(b"\\\\"),
                    b'\n' => prefix.extend_from_slice(b"\\n"),
                    other => prefix.push(other),
                }
            }
            out.push_str(&alloc::format!(
                "\nState:\t{st}\n\
                 Tgid:\t{tgid}\n\
                 Ngid:\t0\n\
                 Pid:\t{pid}\n\
                 PPid:\t{ppid}\n\
                 TracerPid:\t{tracer}\n\
                 Uid:\t{uid}\t{euid}\t{suid}\t{fsuid}\n\
                 Gid:\t{gid}\t{egid}\t{sgid}\t{fsgid}\n\
                 FDSize:\t{fd_capacity}\n\
                 Pgid:\t{pgrp}\n\
                 Sid:\t{sid}\n\
                 VmSize:\t{vsize_kb} kB\n\
                 VmRSS:\t{vsize_kb} kB\n\
                 VmLck:\t{locked_kb} kB\n\
                 Threads:\t{threads}\n\
                 SigQ:\t{rt_len}/{rt_limit}\n\
                 SigPnd:\t{pending:016x}\n\
                 ShdPnd:\t{shared:016x}\n\
                 SigBlk:\t{blocked:016x}\n\
                 SigIgn:\t{sig_ign:016x}\n\
                 SigCgt:\t{sig_cgt:016x}\n",
                st = st,
                tgid = guard.tgid,
                pid = pid,
                ppid = ppid,
                tracer = tracer,
                uid = c.uid,
                euid = c.euid,
                suid = c.suid,
                fsuid = c.fsuid,
                gid = c.gid,
                egid = c.egid,
                sgid = c.sgid,
                fsgid = c.fsgid,
                fd_capacity = fd_capacity,
                pgrp = pgrp,
                sid = sid,
                vsize_kb = vsize_kb,
                locked_kb = guard.aspace.lock().locked_pages() * 4,
                threads = threads,
                rt_len = rt_len,
                rt_limit = rt_limit,
                shared = shared,
                pending = pending,
                blocked = blocked,
                sig_ign = sig_ign,
                sig_cgt = sig_cgt,
            ));
            use core::fmt::Write;
            let caps = c.capabilities;
            let _ = write!(
                out,
                "CapInh:\t{:016x}\n\
                 CapPrm:\t{:016x}\n\
                 CapEff:\t{:016x}\n\
                 CapBnd:\t{:016x}\n\
                 CapAmb:\t0000000000000000\n",
                caps.inheritable, caps.permitted, caps.effective, caps.bounding,
            );
            out.push_str("Groups:\t");
            for gid in c.groups.iter() {
                let _ = write!(out, "{gid} ");
            }
            out.push('\n');
        }
        _ => return None,
    }
    prefix.extend_from_slice(out.as_bytes());
    Some(prefix)
}

/// Contents of `/proc/meminfo`.
///
/// LTP's memory helpers read `MemAvailable` (falling back to `MemFree` +
/// `Cached`) and give up with `TBROK` when the file is missing, which is what
/// made e.g. `fork01` fail. The numbers are the global allocator's: the kernel
/// keeps no page cache, so `Cached`/`Buffers`/swap stay at zero.
fn meminfo() -> Vec<u8> {
    let (total, free) = axalloc::global_allocator().managed_memory();
    let (total_kb, free_kb) = (total / 1024, free / 1024);
    alloc::format!(
        "MemTotal:       {total_kb} kB\n\
         MemFree:        {free_kb} kB\n\
         MemAvailable:   {free_kb} kB\n\
         Buffers:        0 kB\n\
         Cached:         0 kB\n\
         SwapCached:     0 kB\n\
         Active:         0 kB\n\
         Inactive:       0 kB\n\
         SwapTotal:      0 kB\n\
         SwapFree:       0 kB\n\
         Dirty:          0 kB\n\
         Writeback:      0 kB\n\
         AnonPages:      0 kB\n\
         Mapped:         0 kB\n\
         Shmem:          0 kB\n\
         Slab:           0 kB\n\
         SReclaimable:   0 kB\n\
         SUnreclaim:     0 kB\n\
         PageTables:     0 kB\n\
         CommitLimit:    {total_kb} kB\n\
         Committed_AS:   0 kB\n\
         VmallocTotal:   0 kB\n\
         VmallocUsed:    0 kB\n\
         HugePages_Total:       0\n\
         HugePages_Free:        0\n\
         Hugepagesize:          0 kB\n"
    )
    .into_bytes()
}
