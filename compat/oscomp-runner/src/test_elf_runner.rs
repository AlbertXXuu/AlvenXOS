
#![no_std]

extern crate alloc;
use alloc::string::ToString;
use alloc::string::String;
use alloc::format;

/// Run a single ELF test binary and return its exit code.
///
/// This function:
/// 1. Creates a new user address space
/// 2. Loads the ELF binary into it
/// 3. Sets up trap context, stack, and argv
/// 4. Spawns a task to execute the binary
/// 5. Waits for completion and returns the exit code
///
/// Only available on RISC-V (requires trap module).
pub fn run_elf_test(elf_data: &[u8], test_name: &str, extra_args: &[&str], cwd: &str) -> i32 {
    run_elf_test_inner(
        elf_data,
        test_name,
        extra_args,
        cwd,
        None,
        core::time::Duration::from_secs(30),
    )
}

/// A tracked test could not enter user space because the ELF interpreter is missing.
pub const MISSING_INTERPRETER: i32 = -2;

/// Run a test with a bounded process tree and record its cleanup for the suite ledger.
pub fn run_tracked_elf(
    elf_data: &[u8],
    name: &str,
    case: &str,
    extra_args: &[&str],
    cwd: &str,
    timeout: core::time::Duration,
) -> (i32, bool) {
    let mut clean = true;
    let status = run_elf_test_inner(
        elf_data,
        name,
        extra_args,
        cwd,
        Some((case, &mut clean)),
        timeout,
    );
    (status, clean)
}

#[cfg(target_arch = "riscv64")]
fn run_elf_test_inner(
    elf_data: &[u8],
    test_name: &str,
    extra_args: &[&str],
    cwd: &str,
    suite: Option<(&str, &mut bool)>,
    timeout: core::time::Duration,
) -> i32 {
    use crate::process::{self, ProcessState, layout};
    use crate::trap::TrapContext;
    use alloc::sync::Arc;
    use axstd::sync::Mutex;
    use memory_addr::VirtAddr;

    // 阶段 4：init 必须存在并先占住 PID 1，否则第一个测试进程会变成"伪
    // init"。main() 启动时已经创建过它，这里只是防御性再确认一次（幂等）。
    let init = match process::ensure_init_process() {
        Ok(init) => init,
        Err(e) => {
            axlog::warn!("[run_elf_test] cannot ensure init process: {:?}", e);
            return 1;
        }
    };

    // A launched job leads its own process group in init's existing session.
    // Suite cleanup tracks its descendants independently of POSIX job control.
    let pid = process::process_manager().lock().alloc_pid();
    let session = init.lock().model.session.clone();
    let sid = session.lock().sid;
    let mut model = crate::cred::ProcModel::fresh(sid, pid, 0);
    model.session = session;
    model.suite_root = suite.as_ref().map(|_| pid);
    axlog::info!("[run_elf_test] pid={}, test={}", pid, test_name);

    // Create a new user address space
    let mut aspace = match axmm::new_user_aspace(
        layout::user_space_base(),
        layout::user_space_size(),
    ) {
        Ok(a) => a,
        Err(_) => return 1,
    };

    // Map trampoline code into user address space
    crate::trap::map_trampoline_to_user(&mut aspace);

    // Build argv/envp and the real Linux initial stack (with auxv).
    let mut argv: alloc::vec::Vec<String> = alloc::vec![test_name.to_string()];
    for a in extra_args {
        argv.push(String::from(*a));
    }
    let libc_root = if cwd == "/musl" || cwd.starts_with("/musl/") {
        "/musl"
    } else {
        "/glibc"
    };
    let libraries = if libc_root == "/musl" {
        "/musl/lib:/glibc/lib"
    } else {
        "/glibc/lib:/musl/lib"
    };
    let envp: alloc::vec::Vec<String> = alloc::vec![
        format!("PATH=/bin:/usr/bin:/sbin:/usr/sbin:{libc_root}:{libc_root}/ltp/testcases/bin"),
        format!("LD_LIBRARY_PATH={libraries}"),
        format!("LTPROOT={libc_root}/ltp"),
        String::from("HOME=/"),
        String::from("TERM=console"),
        String::from("USER=root"),
        String::from("TMPDIR=/tmp"),
    ];
    let (entry_point, user_sp, heap_base) = match crate::syscall::setup_initial_elf(
        &mut aspace,
        elf_data,
        &argv,
        &envp,
        test_name,
    ) {
        Ok(r) => r,
        Err(e) => {
            axlog::warn!("Failed to load ELF for {}: {:?}", test_name, e);
            if suite.is_some() && e == axerrno::AxError::NotFound {
                return MISSING_INTERPRETER;
            }
            return 1;
        }
    };

    let page_table_root = aspace.page_table_root().as_usize() as u64;

    // TEMP-DBG: 打印初始 entry/sp，确认 brk 的 sp 为什么会跑到 trap_ctx 页
    axlog::warn!(
        "[dbg] test={} entry={:#x} sp={:#x} heap={:#x}",
        test_name, entry_point.as_usize(), user_sp.as_usize(), heap_base.as_usize()
    );

    use axhal::paging::MappingFlags;

    // Unmap any existing mappings at trap_context_base and sigtrampoline
    // that may have been inherited from kernel via copy_mappings_from.
    // These need to be replaced with fresh alloc-backed mappings.
    let _ = aspace.unmap(layout::trap_context_base(), 4096);
    let _ = aspace.unmap(layout::sigtrampoline(), 4096);

    // Map trap context page
    if aspace.map_alloc(layout::trap_context_base(), 4096, MappingFlags::READ | MappingFlags::WRITE, true).is_err() {
        return 1;
    }


    // Map sigreturn trampoline page
    if aspace.map_alloc(layout::sigtrampoline(), 4096, MappingFlags::READ | MappingFlags::EXECUTE | MappingFlags::USER, true).is_err() {
        return 1;
    }
    #[cfg(target_arch = "riscv64")]
    let sigreturn_code: [u8; 8] = [
        0x93, 0x08, 0xb0, 0x08, // li a7, 139
        0x73, 0x00, 0x00, 0x00, // ecall
    ];
    #[cfg(target_arch = "loongarch64")]
    let sigreturn_code: [u8; 8] = [
        0x0b, 0x2c, 0x82, 0x14, // addi.d $a7 ($r11), $zero, 139
        0x00, 0x00, 0x2b, 0x00, // syscall 0
    ];
    #[cfg(not(any(target_arch = "riscv64", target_arch = "loongarch64")))]
    let sigreturn_code: [u8; 8] = [0; 8];
    if aspace.write(layout::sigtrampoline(), &sigreturn_code).is_err() {
        return 1;
    }



    // Set up the trap context with the real initial stack pointer.
    let trap_ctx = TrapContext::app_init_context(
        entry_point.as_usize(),
        user_sp.as_usize(),
        axmm::kernel_page_table_root().as_usize(),
        0,
        crate::trap::trap_handler as usize,
    );
    if aspace.write(layout::trap_context_base(), unsafe {
        core::slice::from_raw_parts(
            &trap_ctx as *const _ as *const u8,
            core::mem::size_of::<TrapContext>(),
        )
    }).is_err() {
        return 1;
    }



    // Create the PCB
    let pcb = Arc::new(Mutex::new(process::ProcessControlBlock {
        pid,
        // A test is its own process: it leads its own thread group.
        tgid: pid,
        ppid: process::INIT_PID, // init process: parent & reaper of every test
        state: ProcessState::Ready,
        exit_code: 0,
        exit_signal: 0,
        aspace: Arc::new(Mutex::new(aspace)),
        ipc: crate::ipc::initial(),
        sem_undo: None,
        shm_attachments: Arc::default(),
        user_stack_base: VirtAddr::from_usize(
            layout::user_stack_top().as_usize() - layout::USER_STACK_SIZE
        ),
        user_stack_size: layout::USER_STACK_SIZE,
        heap_base,
        brk: heap_base,
        mmap_top: heap_base,
        // 阶段 6：no tid word to clear until the test calls
        // `set_tid_address()`/`clone(CLONE_CHILD_CLEARTID)`.
        clear_child_tid: 0,
        robust_list_head: 0,
        fd_table: Arc::new(Mutex::new(process::FdTable::new())),
        fs_context: Arc::new(Mutex::new(crate::memfs::FsContext::new(cwd))),
        umask: Arc::new(core::sync::atomic::AtomicUsize::new(0o022)),
        exe_path: Arc::new(Mutex::new(alloc::format!("/{}", test_name))),
        exe_backing: Some(process::ExecBacking::embedded(elf_data)),
        argv: Arc::new(Mutex::new(argv.clone())),
        children: Arc::new(Mutex::new(alloc::vec::Vec::new())),
        thread_group: Arc::new(Mutex::new(process::ThreadGroup::new_child(
            pid, pid, sid, crate::task::SIGCHLD, process::INIT_PID,
        ))),
        page_table_root: Arc::new(Mutex::new(page_table_root)),
        signal_actions: Arc::new(Mutex::new([process::SigAction::default(); process::MAX_SIGNUM])),
        signal_mask: Arc::new(Mutex::new(axtask::SigSet::new())),
        pending_signals: Arc::new(Mutex::new(Default::default())),
        suspend_saved_mask: None,
        sig_stack: Arc::new(Mutex::new(process::SigStackInfo::default())),
        wait_queue: Arc::new(axtask::WaitQueue::new()),
        vfork_completion: None,
        capture_output: false,
        output_buf: Arc::new(Mutex::new(alloc::vec::Vec::new())),
        model,
    }));

    process::process_manager().lock().add(pcb.clone());

    // Create and spawn the kernel task
    let task_name = alloc::format!("test-{}", test_name);
    let mut task = axtask::TaskInner::new(
        move || crate::trap::trap_return(),
        task_name,
        axconfig::TASK_STACK_SIZE,
    );
    task.init_task_ext(crate::TaskExtImpl::new(pid, true));
    process::spawn_user_task(task, &pcb);

    // Wait for the test to complete by *blocking* on the PCB's wait queue
    // instead of spinning on `yield_now()`: `process::on_process_exit()` (via
    // `process::mark_exited()`) notifies this queue when the test process exits.
    //
    // The timeout is only a safety net for a hanging test (e.g. an endless
    // loop); it relies on the timer interrupt to wake this task up.
    let started = axhal::time::monotonic_time();
    let wait_queue = pcb.lock().wait_queue.clone();
    let tick = core::time::Duration::from_nanos(crate::timer::TICK_INTERVAL_NANOS);
    // Inspect the PCB outside the scheduler's wait-queue guard.
    let exit_code = loop {
        let status = pcb.lock().wait_status();
        if let Some((code, _)) = status {
            break code;
        }
        let elapsed = axhal::time::monotonic_time().saturating_sub(started);
        let remaining = timeout.saturating_sub(elapsed);
        if remaining.is_zero() {
            let state = pcb.lock().state;
            axlog::error!("Test {} timed out after {:?} (state={:?})", test_name, timeout, state);
            break -1;
        }
        wait_queue.wait_timeout(tick.min(remaining));
    };

    // Output captured stdout/stderr
    let output = {
        let pcb_guard = pcb.lock();
        core::mem::take(&mut *pcb_guard.output_buf.lock())
    };
    if !output.is_empty() {
        // Write captured output to UART
        for &byte in &output {
            axhal::console::write_bytes(&[byte]);
        }
    }

    // Stop inherited suite processes, including daemons in new sessions.
    let cleanup = suite
        .as_ref()
        .map(|(name, _)| stop_suite_processes(pid, name, tick));

    // Reap the finished test together with its zombie descendants: without
    // this every test would leave a PCB (plus its address space and fd table)
    // in the process manager.
    //
    // 阶段 4：`reap_zombie_tree(pid)` 只覆盖"测试自己的僵尸子孙"；被
    // `process::on_process_exit()` 过继给 init 的孤儿（父进程先死、或被提前
    // 回收的测试进程留下的子进程）是 init 的孩子，由
    // `reap_zombie_children_of(INIT_PID)` 回收；`reap_orphan_zombies()` 兜底
    // 处理 init 都不存在时的极端情况。
    let reaped = {
        let mut pm = process::process_manager().lock();
        pm.reap_zombie_tree(pid)
            + pm.reap_zombie_children_of(process::INIT_PID)
            + pm.reap_orphan_zombies()
    };
    crate::trace_log!(
        "run_elf_test: pid{} exit_code={}, reaped {} pcb(s), {} left in table",
        pid,
        exit_code,
        reaped,
        process::process_manager().lock().count()
    );

    if let (Some((name, clean)), Some((leftovers, signalled))) = (suite, cleanup) {
        let remaining = suite_pcbs(pid, false).len();
        *clean = remaining == 0;
        println!(
            "[test_runner] {}: session={} initial_live_tasks={} sigkill_queued={} remaining_pcbs={}",
            name, pid, leftovers, signalled, remaining,
        );
        println!("[SUITE-CLEANUP] {name} session={pid} remaining={remaining}");
    }

    exit_code
}

#[cfg(target_arch = "riscv64")]
fn suite_pcbs(
    suite_root: usize,
    live_only: bool,
) -> alloc::vec::Vec<alloc::sync::Arc<axstd::sync::Mutex<crate::process::ProcessControlBlock>>> {
    use crate::process::{ProcessState, process_manager};

    let snapshot = process_manager().lock().pcb_snapshot();
    snapshot
        .into_iter()
        .filter(|pcb| {
            let process = pcb.lock();
            process.model.suite_root == Some(suite_root)
                && (!live_only || process.state != ProcessState::Exited)
        })
        .collect()
}

#[cfg(target_arch = "riscv64")]
fn stop_suite_processes(
    suite_root: usize,
    name: &str,
    tick: core::time::Duration,
) -> (usize, usize) {
    use crate::process::ProcessState;
    use crate::task::SIGKILL;
    use alloc::collections::BTreeSet;
    use alloc::vec::Vec;
    use core::time::Duration;

    let mut live = suite_pcbs(suite_root, true);
    let leftovers = live.len();
    if leftovers != 0 {
        let tids: Vec<_> = live.iter().map(|pcb| pcb.lock().pid).collect();
        println!(
            "[test_runner] {}: script left {} live task(s) from suite {}: {:?}",
            name, leftovers, suite_root, tids,
        );
    }

    let started = axhal::time::monotonic_time();
    let mut signalled = BTreeSet::new();
    let limit = Duration::from_secs(1);
    while !live.is_empty() {
        for pcb in live {
            let process = pcb.lock();
            if process.state != ProcessState::Exited && signalled.insert(process.pid) {
                // Set the real signal. The task's interruptible wait and trap
                // path perform normal exit and release its resources.
                process.pending_signals.lock().add(SIGKILL as i32);
            }
        }
        let elapsed = axhal::time::monotonic_time().saturating_sub(started);
        let remaining = limit.saturating_sub(elapsed);
        if remaining.is_zero() {
            break;
        }
        axtask::sleep(tick.min(remaining));
        live = suite_pcbs(suite_root, true);
    }

    (leftovers, signalled.len())
}

/// Fallback for non-RISC-V: run_elf_test returns -1 (not supported)
#[cfg(not(target_arch = "riscv64"))]
fn run_elf_test_inner(
    _elf_data: &[u8],
    _test_name: &str,
    _extra_args: &[&str],
    _cwd: &str,
    _suite: Option<(&str, &mut bool)>,
    _timeout: core::time::Duration,
) -> i32 {
    -1
}

/// Run an ELF binary from a file path on the filesystem
pub fn run_elf_from_path(path: &str, args: &[&str]) -> i32 {
    axlog::info!("[run_elf_from_path] ========================================");
    axlog::info!("[run_elf_from_path] Loading ELF from: {}", path);
    println!("[run_elf_from_path] Loading ELF from: {}", path);
    
    // QUICK FIX: Use chunked reading to avoid ext4_view's slow read_file_all()
    // This reads the file in smaller chunks which is much faster
    axlog::info!("[run_elf_from_path] Using chunked reading for better performance");
    println!("[run_elf_from_path] Using chunked reading...");
    
    let elf_data = match read_file_chunked(path) {
        Ok(data) => {
            axlog::info!("[run_elf_from_path] Successfully read {} bytes from {}", data.len(), path);
            println!("[run_elf_from_path] Successfully read {} bytes", data.len());
            data
        },
        Err(e) => {
            axlog::error!("[run_elf_from_path] Failed to read {}: {}", path, e);
            println!("Error: Cannot read file {}: {}", path, e);
            return -1;
        }
    };

    if elf_data.is_empty() {
        axlog::error!("[run_elf_from_path] File {} is empty", path);
        println!("Error: File {} is empty", path);
        return -1;
    }

    // Extract the test name from the path
    let test_name = path.rsplit('/').next().unwrap_or(path);
    
    axlog::info!("[run_elf_from_path] Running {} with {} args", test_name, args.len());
    println!("[run_elf_from_path] Running test {}", test_name);
    let cwd = match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    };
    run_elf_test(&elf_data, test_name, args, cwd)
}

/// Read a file through the mounted root filesystem.
///
/// The root filesystem is the read-only `ext4_view` adapter in `myfs.rs`.
/// `axstd::fs::read` returns the whole file and is sufficient for loading
/// test ELF binaries.
fn read_file_chunked(path: &str) -> Result<alloc::vec::Vec<u8>, String> {
    axstd::fs::read(path).map_err(|e| format!("Failed to read {}: {:?}", path, e))
}
