//! Real test runner - loads ELF binaries from ext4 VFS and executes them.

#![no_std]

extern crate alloc;
use alloc::vec::Vec;
use alloc::string::{String, ToString};

const SUITE_NAMES: &[&str] = &[
    "busybox", "basic", "lua", "libctest",
    "iozone", "unixbench", "iperf", "libcbench",
    "lmbench", "cyclictest", "ltp", "netperf",
];

const BASIC_TESTS: &[&str] = &[
    "brk", "chdir", "clone", "close", "dup2", "dup",
    "execve", "exit", "fork", "fstat", "getcwd", "getdents",
    "getpid", "getppid", "gettimeofday", "mkdir_", "mmap", "mount",
    "munmap", "openat", "open", "pipe", "read", "sleep",
    "times", "umount", "uname", "unlink", "wait", "waitpid",
    "write", "yield",
];

fn run_elf_test_from_vfs(path: &str, test_name: &str) -> i32 {
    run_elf_test_from_vfs_args(path, test_name, &[])
}

fn read_test_elf(path: &str) -> Option<Vec<u8>> {
    axlog::warn!("Attempting to read ELF file: {}", path);
    let elf_data = match axstd::fs::read(path) {
        Ok(mut data) => {
            // The suite-preparation script may replace an ELF with a host
            // wrapper script and keep the original as `<name>.elfbin`.
            if data.len() < 4 || &data[..4] != b"\x7fELF" {
                let backup = alloc::format!("{}.elfbin", path);
                if let Ok(orig) = axstd::fs::read(&backup) {
                    data = orig;
                }
            }
            axlog::warn!("Successfully read ELF file: {}, size: {} bytes", path, data.len());
            data
        },
        Err(e) => {
            axlog::error!("  [SKIP] cannot read {}: {:?}", path, e);
            println!("  [SKIP] cannot read {}: {:?}", path, e);
            return None;
        }
    };

    if elf_data.is_empty() {
        axlog::error!("  [SKIP] empty file: {}", path);
        println!("  [SKIP] empty file: {}", path);
        return None;
    }

    Some(elf_data)
}

fn run_elf_test_from_vfs_args(path: &str, test_name: &str, args: &[&str]) -> i32 {
    let Some(elf_data) = read_test_elf(path) else {
        return 0;
    };

    axlog::warn!("Preparing to run test: {} ({})", test_name, path);
    println!("  Running {} ({})...", test_name, path);
    
    let cwd = match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    };
    let exit_code = crate::test_elf_runner::run_elf_test(&elf_data, test_name, args, cwd);
    
    if exit_code == 0 {
        axlog::warn!("  [PASS] {} exited with code {}", test_name, exit_code);
        println!("  [PASS] {} exited with code {}", test_name, exit_code);
    } else {
        axlog::error!("  [FAIL] {} exited with code {}", test_name, exit_code);
        println!("  [FAIL] {} exited with code {}", test_name, exit_code);
    }
    exit_code
}

fn run_basic_suite_real() {
    println!("#### OS COMP TEST GROUP START basic-glibc ####");
    for test_name in BASIC_TESTS {
        let path = alloc::format!("/glibc/basic/{}", test_name);
        axlog::warn!("Attempting to run test: {} at path: {}", test_name, path);
        println!("Testing {} :", test_name);
        
        // [non-UTF-8 comment removed]
        match axstd::fs::metadata(&path) {
            Ok(metadata) => {
                axlog::warn!("File {} exists. Size: {} bytes", path, metadata.len());
                run_elf_test_from_vfs(&path, test_name);
            },
            Err(e) => {
                axlog::error!("File {} does not exist or cannot be accessed: {:?}", path, e);
                println!("  [ERROR] File {} does not exist or cannot be accessed", path);
            }
        }
    }
    println!("#### OS COMP TEST GROUP END basic-glibc ####");
}

fn run_single_binary_suite(suite_name: &str, binary_name: &str) {
    println!("#### OS COMP TEST GROUP START {}-glibc ####", suite_name);
    let path = alloc::format!("/glibc/{}/{}", suite_name, binary_name);
    println!("Testing {} :", binary_name);
    run_elf_test_from_vfs(&path, binary_name);
    println!("#### OS COMP TEST GROUP END {}-glibc ####", suite_name);
}

fn run_busybox_suite_real() {
    println!("#### OS COMP TEST GROUP START busybox-glibc ####");
    run_elf_test_from_vfs_args("/glibc/busybox", "busybox", &["echo", "hello from busybox"]);
    println!("#### OS COMP TEST GROUP END busybox-glibc ####");
}

fn run_lua_suite_real() {
    run_single_binary_suite("lua", "lua");
}

fn run_libcbench_suite_real() {
    run_single_binary_suite("libcbench", "libc-bench");
}

fn run_libctest_suite_real() {
    println!("#### OS COMP TEST GROUP START libctest-glibc ####");
    let sample_tests = &[
        "src/functional/baseline",
        "src/functional/string",
        "src/functional/stdio",
    ];
    for test in sample_tests {
        let path = alloc::format!("/glibc/libctest/{}", test);
        println!("Testing {} :", test);
        run_elf_test_from_vfs(&path, test);
    }
    println!("#### OS COMP TEST GROUP END libctest-glibc ####");
}

fn run_unixbench_suite_real() {
    println!("#### OS COMP TEST GROUP START unixbench-glibc ####");
    println!("[SKIP] unixbench (requires chdir and complex shell scripts)");
    println!("#### OS COMP TEST GROUP END unixbench-glibc ####");
}

fn run_lmbench_suite_real() {
    println!("#### OS COMP TEST GROUP START lmbench-glibc ####");
    println!("[SKIP] lmbench (requires special setup)");
    println!("#### OS COMP TEST GROUP END lmbench-glibc ####");
}

fn run_ltp_suite_real() {
    println!("#### OS COMP TEST GROUP START ltp-glibc ####");
    let ltp_tests = &["stat", "getpid", "fork01"];
    for test in ltp_tests {
        let path = alloc::format!("/glibc/ltp/testcases/bin/{}", test);
        println!("Testing {} :", test);
        run_elf_test_from_vfs(&path, test);
    }
    println!("#### OS COMP TEST GROUP END ltp-glibc ####");
}

fn run_suite_script(group: &str, script: &str, measure_file_io: bool) -> bool {
    if !axstd::fs::metadata(script).is_ok_and(|meta| meta.is_file() && meta.len() != 0) {
        println!("[SKIP] {}: missing or empty suite script {}", group, script);
        return true;
    }
    let Some(busybox) = read_test_elf("/glibc/busybox") else {
        println!("[SKIP] {}: cannot start BusyBox shell", group);
        return true;
    };

    // The image script prints its own group boundaries and per-case results.
    // Its final echo can exit successfully even when a workload has failed.
    println!("[test_runner] {}: executing {}", group, script);
    // The bare contest image has BusyBox but no /bin/sleep. Expose the applet
    // to the scripts without editing their commands or scheduling delays.
    let command = if measure_file_io {
        // iozone reports measurements but its final echo hides child exit codes.
        r#"set -e; . "$1""#
    } else {
        r#"sleep() { ./busybox sleep "$@"; }; . "$1""#
    };
    // Keep syscall and switch tracing from dominating disk benchmark timings.
    let verbose = crate::trace::verbose();
    if measure_file_io {
        crate::trace::set_verbose(false);
    }
    // The watchdog covers the entire script, including all its measured cases
    // and process setup. Keep the normal 30 s budget for iPerf and plain ELFs.
    let seconds = match group {
        "iozone-glibc" => 180,
        "cyclictest-glibc" | "netperf-glibc" => 90,
        _ => 30,
    };
    let timeout = core::time::Duration::from_secs(seconds);
    let (status, clean) = crate::test_elf_runner::run_elf_suite_script(
        &busybox,
        group,
        &["sh", "-c", command, "oscomp-suite", script],
        "/glibc",
        timeout,
    );
    if measure_file_io {
        crate::trace::set_verbose(verbose);
    }
    println!("[test_runner] {}: shell exit {}", group, status);
    if measure_file_io {
        if status == 0 {
            println!("  [PASS] {} script exited with code 0", group);
        } else {
            println!("  [FAIL] {} script exited with code {}", group, status);
        }
    }
    if !clean {
        println!(
            "[test_runner] {}: session cleanup incomplete; stopping remaining groups",
            group
        );
    }
    clean
}

fn run_extended_io_suite(group: &str, script: &str, measure_file_io: bool) -> bool {
    if option_env!("ALVENX_TEST_IO") == Some("1") {
        return run_suite_script(group, script, measure_file_io);
    }
    println!("#### OS COMP TEST GROUP START {} ####", group);
    println!(
        "  [SKIP] {}: enable with ALVENX_TEST_IO=1 at build time",
        group
    );
    println!("#### OS COMP TEST GROUP END {} ####", group);
    true
}

pub fn run_all_tests() {
    println!("[test_runner] running ALL suites with real ELF execution from VFS");

    for suite_name in SUITE_NAMES {

        match *suite_name {
            "basic" => run_basic_suite_real(),
            "busybox" => run_busybox_suite_real(),
            "lua" => run_lua_suite_real(),
            "libctest" => run_libctest_suite_real(),
            "iozone" => {
                if !run_extended_io_suite("iozone-glibc", "/glibc/iozone_testcode.sh", true) {
                    return;
                }
            }
            "unixbench" => run_unixbench_suite_real(),
            "iperf" => {
                if !run_extended_io_suite("iperf-glibc", "/glibc/iperf_testcode.sh", false) {
                    return;
                }
            }
            "libcbench" => run_libcbench_suite_real(),
            "lmbench" => run_lmbench_suite_real(),
            "cyclictest" => {
                if !run_suite_script("cyclictest-glibc", "/glibc/cyclictest_testcode.sh", false) {
                    return;
                }
            }
            "ltp" => run_ltp_suite_real(),
            "netperf" => {
                if !run_suite_script("netperf-glibc", "/glibc/netperf_testcode.sh", false) {
                    return;
                }
            }
            _ => {}
        }
    }

    println!("[test_runner] all suites completed.");
}
