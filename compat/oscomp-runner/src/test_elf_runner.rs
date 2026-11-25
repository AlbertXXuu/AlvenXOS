
#![no_std]

extern crate alloc;
use alloc::string::ToString;
use axerrno::{AxError, AxResult, LinuxError};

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
#[cfg(target_arch = "riscv64")]
pub fn run_elf_test(
    elf_data: &[u8],
    path: &str,
    test_name: &str,
    extra_args: &[&str],
    required_output: Option<&str>,
) -> i32 {
    use crate::process::{self, ProcessState, layout};
    use crate::trap::TrapContext;
    use alloc::sync::Arc;
    use axstd::sync::Mutex;
    use memory_addr::VirtAddr;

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

    // Load the ELF
    let (entry_point, _stack_top, heap_base) = match crate::elf_loader::load_elf(
        elf_data,
        &mut aspace,
        layout::user_stack_top(),
        layout::USER_STACK_SIZE,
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
    if aspace.map_alloc(layout::sigtrampoline(), 4096, MappingFlags::READ | MappingFlags::EXECUTE, true).is_err() {
        return 1;
    }
    let sigreturn_code: [u8; 8] = [
        0x93, 0x08, 0xb0, 0x08, // li a7, 139
        0x73, 0x00, 0x00, 0x00, // ecall
    ];
    if aspace.write(layout::sigtrampoline(), &sigreturn_code).is_err() {
        return 1;
    }

    let argv: alloc::vec::Vec<_> = core::iter::once(test_name).chain(extra_args.iter().copied()).collect();
    let Ok(stack_pointer) = crate::elf_loader::setup_initial_stack(
        &aspace, layout::user_stack_top(), layout::USER_STACK_SIZE, &argv, &[],
    ) else {
        return 1;
    };

    let mut trap_ctx_mod = TrapContext::app_init_context(
        entry_point.as_usize(),
        stack_pointer,
        axmm::kernel_page_table_root().as_usize(),
        0,
        crate::trap::trap_handler as usize,
    );
    trap_ctx_mod.x[10] = argv.len();
    trap_ctx_mod.x[11] = stack_pointer + core::mem::size_of::<usize>();
    if aspace.write(layout::trap_context_base(), unsafe {
        core::slice::from_raw_parts(
            &trap_ctx_mod as *const _ as *const u8,
            core::mem::size_of::<TrapContext>(),
        )
    }).is_err() {
        return 1;
    }

    // Create the PCB
    let cpu_times = Arc::new(process::CpuTimes::default());
    let pcb = Arc::new(Mutex::new(process::ProcessControlBlock {
        pid,
        ppid: 1, // init process
        state: ProcessState::Ready,
        exit_code: 0,
        cpu_times: cpu_times.clone(),
        aspace: Arc::new(Mutex::new(aspace)),
        user_stack_base: VirtAddr::from_usize(
            layout::user_stack_top().as_usize() - layout::USER_STACK_SIZE
        ),
        user_stack_size: layout::USER_STACK_SIZE,
        heap_base,
        brk: heap_base,
        fd_table: Arc::new(Mutex::new(process::FdTable::new())),
        cwd: Arc::new(Mutex::new(path.rsplit_once('/').map_or("/", |(dir, _)| {
            if dir.is_empty() { "/" } else { dir }
        }).to_string())),
        children: Arc::new(Mutex::new(alloc::vec::Vec::new())),
        trap_ctx_vaddr: layout::trap_context_base(),
        page_table_root: Arc::new(Mutex::new(page_table_root)),
        signal_actions: Arc::new(Mutex::new([process::SigAction::default(); process::MAX_SIGNUM])),
        signal_mask: Arc::new(Mutex::new(axtask::SigSet::new())),
        pending_signals: Arc::new(Mutex::new(axtask::SigSet::new())),
        sig_stack: Arc::new(Mutex::new(process::SigStackInfo::default())),
        capture_output: true,
        output_buf: Arc::new(Mutex::new(alloc::vec::Vec::new())),
    }));

    process::process_manager().lock().add(pcb.clone());

    // Create and spawn the kernel task
    let task_name = alloc::format!("test-{}", test_name);
    let mut task = axtask::TaskInner::new(
        move || {
            crate::trap::trap_return();
        },
        task_name,
        axconfig::TASK_STACK_SIZE,
    );
    task.init_task_ext(crate::TaskExtImpl { pid, is_user: true, cpu_times });
    axtask::spawn_task(task);

    axlog::info!("[run_elf_test] task spawned for pid={}, waiting for completion...", pid);

    // Use elapsed time so the timeout does not depend on how fast QEMU yields.
    let timeout = core::time::Duration::from_secs(15);
    let started = axhal::time::monotonic_time();
    let exit_code = loop {
        let pcb_guard = pcb.lock();
        if pcb_guard.state == ProcessState::Exited {
            break pcb_guard.exit_code;
        }
        drop(pcb_guard);
        if axhal::time::monotonic_time().saturating_sub(started) >= timeout {
            axlog::error!("Test {} (pid {}) timed out after {:?}", test_name, pid, timeout);
            break -1;
        }
        axtask::sleep(core::time::Duration::from_millis(1));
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

    if exit_code == 0
        && let Some(required) = required_output
        && !output.split(|&byte| byte == b'\n').any(|line| line.trim_ascii() == required.as_bytes())
    {
        axlog::error!("Test {} exited without printing {:?}", test_name, required);
        return 1;
    }
    exit_code
}

/// Fallback for non-RISC-V: run_elf_test returns -1 (not supported)
#[cfg(not(target_arch = "riscv64"))]
pub fn run_elf_test(
    _elf_data: &[u8], _path: &str, _test_name: &str, _extra_args: &[&str], _required_output: Option<&str>,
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
    run_elf_test(&elf_data, path, test_name, args, None)
}

/// Read a file from the ext4 test disk or the root filesystem.
pub(crate) fn read_file_chunked(path: &str) -> AxResult<alloc::vec::Vec<u8>> {
    if let Some(ctx) = crate::myfs::create_axfs_context() {
        let location = match ctx.resolve(path) {
            Ok(loc) => loc,
            Err(LinuxError::ENOENT) => return read_file_fallback(path),
            Err(err) => return Err(err.into()),
        };
        let file = location.entry().as_file()?;
        let size = usize::try_from(location.len()?).map_err(|_| AxError::NoMemory)?;
        let mut buffer = alloc::vec::Vec::new();
        buffer.try_reserve_exact(size).map_err(|_| AxError::NoMemory)?;
        buffer.resize(size, 0);
        let mut offset = 0;
        while offset < size {
            let count = file.read_at(&mut buffer[offset..], offset as u64)?;
            if count == 0 {
                break;
            }
            offset += count;
        }
        buffer.truncate(offset);
        return Ok(buffer);
    }
    read_file_fallback(path)
}

/// Read a file from the root filesystem in chunks.
fn read_file_fallback(path: &str) -> AxResult<alloc::vec::Vec<u8>> {

    use axstd::fs::File;
    use axstd::io::Read;

    // Open the file
    let mut file = File::open(path)?;

    // Get file size
    let size = usize::try_from(file.metadata()?.len()).map_err(|_| AxError::NoMemory)?;

    println!("[read_file_chunked] File size: {} bytes", size);

    // Allocate buffer
    let mut buffer = alloc::vec::Vec::new();
    buffer.try_reserve_exact(size).map_err(|_| AxError::NoMemory)?;
    buffer.resize(size, 0);

    // Read in chunks of 64KB to avoid blocking
    const CHUNK_SIZE: usize = 65536; // 64KB chunks
    let mut total_read = 0;

    while total_read < size {
        let chunk_size = core::cmp::min(CHUNK_SIZE, size - total_read);
        let chunk = &mut buffer[total_read..total_read + chunk_size];

        match file.read(chunk) {
            Ok(0) => break, // EOF
            Ok(n) => {
                total_read += n;
                if total_read % (CHUNK_SIZE * 4) == 0 {
                    println!("[read_file_chunked] Progress: {} / {} bytes", total_read, size);
                }
            }
            Err(err) => return Err(err.into()),
        }
    }

    if total_read != size {
        buffer.truncate(total_read);
    }

    println!("[read_file_chunked] Read complete: {} bytes", total_read);
    Ok(buffer)
}
