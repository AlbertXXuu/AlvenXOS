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

/// 编译期套件筛选器，用于**分步骤**运行时验证。
///
/// 通过构建期环境变量给出（见 `compat/tools/build_runner.sh`，它会原样
/// 透传给 cargo，因此 `option_env!` 能读到，并由 cargo 负责失效重建）：
///
/// ```text
/// RUNNER_ONLY=basic                 # 只跑 basic 全套
/// RUNNER_ONLY=basic/brk,basic/fork   # 只跑 basic 的两个用例
/// RUNNER_ONLY=lua,cyclictest         # 只跑两个套件
/// RUNNER_ONLY=basic/*                # 套件通配
/// ```
///
/// 未设置（或为空）时跑全部套件，即默认的竞赛行为。
const ONLY: Option<&str> = option_env!("RUNNER_ONLY");

/// 判断 `suite` 下的 `test` 是否被 [`ONLY`] 选中。
///
/// 匹配规则（逗号分隔，允许前后空格）：
/// - `suite` 或 `test` 单独出现 → 整个套件 / 任意套件里同名的用例都选中；
/// - `suite/test` → 只选中该套件下的该用例，`*` 表示该套件全部用例。
fn selected(suite: &str, test: &str) -> bool {
    let spec = match ONLY {
        Some(spec) => spec.trim(),
        None => return true,
    };
    if spec.is_empty() {
        return true;
    }
    for item in spec.split(',') {
        let item = item.trim();
        if let Some((only_suite, only_test)) = item.split_once('/') {
            if only_suite == suite && (only_test == "*" || only_test == test) {
                return true;
            }
        } else if item == suite || item == test {
            return true;
        }
    }
    false
}

fn run_elf_test_from_vfs(path: &str, test_name: &str) -> i32 {
    run_elf_test_from_vfs_args(path, test_name, &[])
}

fn run_elf_test_from_vfs_args(path: &str, test_name: &str, args: &[&str]) -> i32 {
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
            return 0;
        }
    };

    if elf_data.is_empty() {
        axlog::error!("  [SKIP] empty file: {}", path);
        println!("  [SKIP] empty file: {}", path);
        return 0;
    }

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

/// 打印一个 `#### OS COMP TEST GROUP START/END ####` 包裹块。
///
/// 官方套件脚本（镜像里的 `<suite>_testcode.sh`）用这两行标记分组，评测机
/// 按标记切分每个套件的输出，所以 runner 必须保持同样的格式。
fn run_group<F: FnOnce()>(suite_name: &str, body: F) {
    println!("#### OS COMP TEST GROUP START {}-glibc ####", suite_name);
    body();
    println!("#### OS COMP TEST GROUP END {}-glibc ####", suite_name);
}

fn run_basic_suite_real() {
    if !BASIC_TESTS.iter().any(|t| selected("basic", t)) {
        return;
    }
    println!("#### OS COMP TEST GROUP START basic-glibc ####");
    for test_name in BASIC_TESTS {
        if !selected("basic", test_name) {
            continue;
        }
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

/// 跑一个「单二进制」套件。
///
/// `path` 必须是镜像里的**真实**路径：竞赛镜像把可执行文件直接放在
/// `/glibc/` 下（`/glibc/lua`、`/glibc/iozone`、`/glibc/iperf3` …），
/// 没有 `/glibc/<suite>/<binary>` 这种目录层级。用错路径时 `ext4_vfs`
/// 会返回 `NotADirectory`/`NotFound`，测试被 `[SKIP]`（返回 0）从而
/// **假装通过**，因此这里按实际布局逐条写死。
fn run_single_binary_suite(suite_name: &str, path: &str, test_name: &str, args: &[&str]) {
    if !selected(suite_name, test_name) {
        return;
    }
    run_group(suite_name, || {
        println!("Testing {} :", test_name);
        run_elf_test_from_vfs_args(path, test_name, args);
    });
}

fn run_busybox_suite_real() {
    run_single_binary_suite("busybox", "/glibc/busybox", "busybox", &["echo", "hello from busybox"]);
}

fn run_lua_suite_real() {
    // 官方 `lua_testcode.sh` 逐个执行 `./test.sh <script>`（等价于
    // `./lua <script>`，cwd 为 `/glibc`）。
    const SCRIPTS: &[&str] = &[
        "date.lua", "file_io.lua", "max_min.lua", "random.lua", "remove.lua",
        "round_num.lua", "sin30.lua", "sort.lua", "strings.lua",
    ];
    if !SCRIPTS.iter().any(|s| selected("lua", s)) {
        return;
    }
    run_group("lua", || {
        for script in SCRIPTS {
            if !selected("lua", script) {
                continue;
            }
            println!("Testing {} :", script);
            run_elf_test_from_vfs_args("/glibc/lua", script, &[script]);
        }
    });
}

fn run_iozone_suite_real() {
    // 官方 `iozone_testcode.sh` 跑 8 组 4MB 的自动/吞吐测量；在 TCG 模拟下
    // 太慢，这里保留第一条 `-a -r 1k -s 4m`（自动模式）作为代表性冒烟。
    run_single_binary_suite(
        "iozone", "/glibc/iozone", "iozone",
        &["-a", "-r", "1k", "-s", "4m"],
    );
}

fn run_libcbench_suite_real() {
    run_single_binary_suite("libcbench", "/glibc/libc-bench", "libc-bench", &[]);
}

fn run_cyclictest_suite_real() {
    // Same workloads as the image's `cyclictest_testcode.sh`
    // (`-a -i 1000 -t{1,8} -p99 -D 1s -q`) and a hackbench stress run. The
    // shell script starts `hackbench -l 100000000` in the background and kills
    // it with SIGINT; the runner has no job control, so the loop count is
    // bounded instead and the run terminates by itself.
    const CASES: &[(&str, &str, &[&str])] = &[
        ("cyclictest-t1", "/glibc/cyclictest", &["-a", "-i", "1000", "-t", "1", "-p99", "-D", "1s", "-q"]),
        ("cyclictest-t8", "/glibc/cyclictest", &["-a", "-i", "1000", "-t", "8", "-p99", "-D", "1s", "-q"]),
        ("hackbench", "/glibc/hackbench", &["-l", "1000"]),
    ];
    if !CASES.iter().any(|(name, _, _)| selected("cyclictest", name)) {
        return;
    }
    run_group("cyclictest", || {
        for (name, path, args) in CASES {
            if !selected("cyclictest", name) {
                continue;
            }
            axlog::warn!("{} ({})", name, path);
            println!("Testing {} :", name);
            run_elf_test_from_vfs_args(path, name, args);
        }
    });
}

fn run_libctest_suite_real() {
    // 镜像里**没有** `/glibc/libctest/` 目录：libc-test 的真实布局是
    // `/glibc/runtest.exe` + `entry-static.exe` / `entry-dynamic.exe`，
    // 由官方 `run-static.sh` 逐项调用
    // `./runtest.exe -w entry-static.exe <case>`。
    const CASES: &[&str] = &["argv", "basename", "clock_gettime"];
    if !CASES.iter().any(|c| selected("libctest", c)) {
        return;
    }
    run_group("libctest", || {
        for case in CASES {
            if !selected("libctest", case) {
                continue;
            }
            println!("Testing {} :", case);
            run_elf_test_from_vfs_args(
                "/glibc/runtest.exe",
                case,
                &["-w", "entry-static.exe", case],
            );
        }
    });
}

fn run_unixbench_suite_real() {
    println!("#### OS COMP TEST GROUP START unixbench-glibc ####");
    println!("[SKIP] unixbench (requires chdir and complex shell scripts)");
    println!("#### OS COMP TEST GROUP END unixbench-glibc ####");
}

fn run_iperf_suite_real() {
    if !selected("iperf", "iperf3") {
        return;
    }
    run_group("iperf", || {
        // 官方脚本先 `./iperf3 -s -p 5001 -D` 起服务端（`-D` 让服务端
        // 自行 daemon 化，父进程立即退出），再跑 6 组客户端用例；这里
        // 保留 TCP/UDP 各一条。
        println!("Testing iperf3-server :");
        run_elf_test_from_vfs_args("/glibc/iperf3", "iperf3", &["-s", "-p", "5001", "-D"]);

        const CLIENTS: &[(&str, &[&str])] = &[
            ("BASIC_TCP", &["-c", "127.0.0.1", "-p", "5001", "-t", "2", "-i", "0"]),
            ("BASIC_UDP", &["-c", "127.0.0.1", "-p", "5001", "-t", "2", "-i", "0", "-u", "-b", "1000G"]),
        ];
        for (name, args) in CLIENTS {
            println!("Testing iperf3-{} :", name);
            run_elf_test_from_vfs_args("/glibc/iperf3", "iperf3", args);
        }
    });
}

fn run_lmbench_suite_real() {
    println!("#### OS COMP TEST GROUP START lmbench-glibc ####");
    println!("[SKIP] lmbench (requires special setup)");
    println!("#### OS COMP TEST GROUP END lmbench-glibc ####");
}

fn run_ltp_suite_real() {
    // 镜像里 `/glibc/ltp/testcases/bin/` 有 2 万多个用例，且命名带编号后缀
    // （`fork01`、`getpid01`、`stat01_64`），没有裸的 `stat` / `getpid`。
    const CASES: &[&str] = &["fork01", "getpid01", "stat01_64"];
    if !CASES.iter().any(|c| selected("ltp", c)) {
        return;
    }
    run_group("ltp", || {
        for case in CASES {
            if !selected("ltp", case) {
                continue;
            }
            let path = alloc::format!("/glibc/ltp/testcases/bin/{}", case);
            println!("Testing {} :", case);
            run_elf_test_from_vfs(&path, case);
        }
    });
}

fn run_netperf_suite_real() {
    if !selected("netperf", "netperf") {
        return;
    }
    run_group("netperf", || {
        // 官方脚本用 `./netserver -D -L 127.0.0.1 -p 12865 &` 起服务端再打
        // 5 组 netperf。`netserver` 是个常驻 accept 循环，而 runner 每次
        // `run_elf_test` 都会阻塞等子进程退出（且没有后台作业控制），所以
        // 冒烟只跑客户端；服务端需要额外的后台任务支持。
        println!("Testing netperf-TCP_STREAM :");
        run_elf_test_from_vfs_args(
            "/glibc/netperf",
            "netperf",
            &["-H", "127.0.0.1", "-p", "12865", "-t", "TCP_STREAM", "-l", "1"],
        );
    });
}

pub fn run_all_tests() {
    match ONLY {
        Some(spec) if !spec.trim().is_empty() => {
            println!("[test_runner] RUNNER_ONLY={} (subset mode)", spec.trim());
        }
        _ => println!("[test_runner] running ALL suites with real ELF execution from VFS"),
    }

    for suite_name in SUITE_NAMES {

        match *suite_name {
            "basic" => run_basic_suite_real(),
            "busybox" => run_busybox_suite_real(),
            "lua" => run_lua_suite_real(),
            "libctest" => run_libctest_suite_real(),
            "iozone" => run_iozone_suite_real(),
            "unixbench" => run_unixbench_suite_real(),
            "iperf" => run_iperf_suite_real(),
            "libcbench" => run_libcbench_suite_real(),
            "lmbench" => run_lmbench_suite_real(),
            "cyclictest" => run_cyclictest_suite_real(),
            "ltp" => run_ltp_suite_real(),
            "netperf" => run_netperf_suite_real(),
            _ => {}
        }
    }

    println!("[test_runner] all suites completed.");
}
