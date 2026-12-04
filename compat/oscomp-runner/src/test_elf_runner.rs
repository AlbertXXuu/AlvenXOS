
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
/// Only available on architectures with a real user-mode trap implementation
/// (`has_user_trap`: RISC-V and LoongArch64 today).
#[cfg(has_user_trap)]
pub fn run_elf_test(elf_data: &[u8], test_name: &str, extra_args: &[&str], cwd: &str) -> i32 {
    use crate::process::{self, ProcessState, layout};
    use crate::trap::TrapContext;
    use alloc::sync::Arc;
    use axstd::sync::Mutex;
    use memory_addr::VirtAddr;

    // 阶段 4：init 必须存在并先占住 PID 1，否则第一个测试进程会变成"伪
    // init"。main() 启动时已经创建过它，这里只是防御性再确认一次（幂等）。
    if let Err(e) = process::ensure_init_process() {
        axlog::warn!("[run_elf_test] cannot ensure init process: {:?}", e);
    }

    // Allocate a new PID
    let pid = process::process_manager().lock().alloc_pid();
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
    let envp: alloc::vec::Vec<String> = alloc::vec![
        String::from("PATH=/bin:/usr/bin:/sbin:/usr/sbin"),
        // 动态链接的测试程序（LTP / netperf …）的 `libc.so.6` 由用户态
        // `ld.so` 自己加载：它只搜索 `DT_RUNPATH`、`/etc/ld.so.cache` 和默认
        // 目录，而竞赛镜像把库放在 `/glibc/lib`（以及 musl 的 `/musl/lib`）。
        // 没有这个变量时 ld.so 找不到 libc，程序会以退出码 127 结束。
        String::from("LD_LIBRARY_PATH=/glibc/lib:/musl/lib"),
        String::from("HOME=/"),
        String::from("TERM=console"),
        String::from("USER=root"),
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
            return 1;
        }
    };

    let page_table_root = aspace.page_table_root().as_usize() as u64;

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
    // 跳板字节来自架构层（唯一一份）。
    if aspace.write(layout::sigtrampoline(), &crate::trap::sigreturn_trampoline()).is_err() {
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
        // 阶段 5（退出/回收竞态）：测试进程的任务还在下面才创建，摘表权归它自己
        // （见 `process::finish_exit`）；父进程/runner 提前回收只会登记
        // `reap_pending`。
        task_gone: false,
        reap_pending: false,
        aspace: Arc::new(Mutex::new(aspace)),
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
        fd_table: Arc::new(Mutex::new(process::FdTable::new())),
        cwd: Arc::new(Mutex::new(alloc::string::String::from(cwd))),
        exe_path: Arc::new(Mutex::new(alloc::format!("/{}", test_name))),
        argv: Arc::new(Mutex::new(argv.clone())),
        children: Arc::new(Mutex::new(alloc::vec::Vec::new())),
        thread_group: Arc::new(Mutex::new(process::ThreadGroup::new(pid))),
        page_table_root: Arc::new(Mutex::new(page_table_root)),
        signal_actions: Arc::new(Mutex::new([process::SigAction::default(); process::MAX_SIGNUM])),
        signal_mask: Arc::new(Mutex::new(axtask::SigSet::new())),
        pending_signals: Arc::new(Mutex::new(axtask::SigSet::new())),
        sig_stack: Arc::new(Mutex::new(process::SigStackInfo::default())),
        wait_queue: Arc::new(axtask::WaitQueue::new()),
        capture_output: false,
        output_buf: Arc::new(Mutex::new(alloc::vec::Vec::new())),
        model: crate::cred::ProcModel::fresh(pid, pid, 0),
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
    axtask::spawn_task(task);

    // Wait for the test to complete by *blocking* on the PCB's wait queue
    // instead of spinning on `yield_now()`: `process::on_process_exit()` (via
    // `process::mark_exited()`) notifies this queue when the test process exits.
    //
    // The timeout is only a safety net for a hanging test (e.g. an endless
    // loop); it relies on the timer interrupt to wake this task up.
    //
    // 注意：条件必须**在 wait queue 锁之外**求值。
    // `WaitQueue::wait_timeout_until(.., cond)` 会在持有队列 `SpinNoIrq`（并
    // 关抢占）的情况下调用 `cond`，而 `pcb` 用的是 `axsync::Mutex` —— 一个
    // **睡眠锁**（`RawMutex::lock()` 被占用时会走 `wq.wait_until` 再套一层
    // `blocked_resched`）。于是 `preempt_disable_count` 变成 2(外层) + 2(内层)
    // = 4，直接命中 `assert!(curr.can_preempt(2))`：
    //
    //   panicked: assertion failed: curr.can_preempt(2)   (axtask/run_queue.rs)
    //
    // 所以这里改成"先查条件、再短暂等待"的循环：`on_process_exit()` 的
    // `notify_one()` 仍然会立刻唤醒我们，10ms 只是条件漏检时的兜底轮询。
    let timeout = core::time::Duration::from_secs(30);
    let wait_queue = pcb.lock().wait_queue.clone();
    let deadline = axhal::time::wall_time() + timeout;
    let mut timed_out = true;
    loop {
        // 阶段 5：测试进程可能开了线程。只有 leader 退出**且**线程组已清空，
        // 这个测试才算真正跑完（`exit_group()` 会立刻清空列表，所以 libc 的
        // `exit()` 不会因此多等）。
        let done = {
            let guard = pcb.lock();
            guard.state == ProcessState::Exited && guard.thread_group.lock().is_empty()
        };
        if done {
            timed_out = false;
            break;
        }
        if axhal::time::wall_time() >= deadline {
            break;
        }
        wait_queue.wait_timeout(core::time::Duration::from_millis(10));
    }

    let exit_code = if timed_out {
        let pcb_guard = pcb.lock();
        axlog::error!(
            "Test {} timed out after {:?} (state={:?}, exit_code={})",
            test_name, timeout, pcb_guard.state, pcb_guard.exit_code
        );
        -1 // timeout
    } else {
        pcb.lock().exit_code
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

    exit_code
}

/// Fallback for architectures without a user-mode trap implementation:
/// `run_elf_test` returns -1 (not supported).
#[cfg(not(has_user_trap))]
pub fn run_elf_test(
    _elf_data: &[u8],
    _test_name: &str,
    _extra_args: &[&str],
    _cwd: &str,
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
