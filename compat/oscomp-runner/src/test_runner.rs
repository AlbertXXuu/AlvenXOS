//! Runs the RV64 competition image's glibc or musl suite entries.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

const SUITE_NAMES: &[&str] = &[
    "basic",
    "busybox",
    "lua",
    "ltp",
    "iozone",
    "iperf",
    "cyclictest",
    "netperf",
    "libcbench",
    "unixbench",
    "lmbench",
    "libctest",
];

const DEFAULT_LTP: &str = "fork01:30,getpid01:30,getpid02:30,stat01:30,stat02:30,stat03:30";

struct Suite<'a> {
    root: &'a str,
    busybox: &'a [u8],
}

fn read_text(path: &str) -> Option<String> {
    let bytes = axstd::fs::read(path).ok()?;
    String::from_utf8(bytes).ok()
}

fn plan(case: &str) {
    println!("[SUITE-PLAN] {case}");
}

fn record(case: &str, status: &str, exit: Option<i32>) {
    match exit {
        Some(code) => println!("[SUITE-CASE] {case} status={status} exit={code}"),
        None => println!("[SUITE-CASE] {case} status={status} exit=-"),
    }
}

fn command_id(index: usize) -> String {
    format!("cmd-{:02}", index + 1)
}

impl Suite<'_> {
    fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.root)
    }

    fn original(&self, name: &str) -> Option<String> {
        let path = self.path(name);
        let script = read_text(&path);
        if script.is_none() {
            println!("[test_runner] missing or unreadable original entry {path}");
        }
        script
    }

    fn run_case(
        &self,
        case: &str,
        name: &str,
        elf: &[u8],
        args: &[&str],
        cwd: &str,
        seconds: u64,
        ltp: bool,
    ) -> bool {
        println!("[SUITE-CASE-START] {case}");
        let (code, clean) = crate::test_elf_runner::run_tracked_elf(
            elf,
            name,
            case,
            args,
            cwd,
            Duration::from_secs(seconds),
        );
        if code == crate::test_elf_runner::MISSING_INTERPRETER {
            println!("[test_runner] {case}: ELF interpreter missing; case not started");
            record(case, "not_run", None);
            return clean;
        }
        let status = match code {
            0 | 1 if name == "runtest.exe" => "reported",
            0 => "pass",
            -1 => "timeout",
            code if ltp && code & (1 | 2 | 4) == 0 && code & 32 != 0 => "skip",
            _ => "fail",
        };
        record(case, status, Some(code));
        clean
    }

    fn direct(
        &self,
        case: &str,
        program: &str,
        args: &[&str],
        cwd: &str,
        seconds: u64,
        ltp: bool,
    ) -> bool {
        let path = self.path(program);
        let Some(elf) = axstd::fs::read(&path)
            .ok()
            .filter(|data| data.starts_with(b"\x7fELF"))
        else {
            println!("[test_runner] missing or non-ELF test binary {path}");
            record(case, "skip", None);
            return true;
        };
        self.run_case(
            case,
            program.rsplit('/').next().unwrap_or(program),
            &elf,
            args,
            cwd,
            seconds,
            ltp,
        )
    }

    fn shell_case(&self, suite: &str, case: &str, command: &str, seconds: u64) -> bool {
        let shell = format!("set -o pipefail;\n{command}");
        println!("[SUITE-CASE-START] {case}");
        let (code, clean) = crate::test_elf_runner::run_tracked_elf(
            self.busybox,
            "busybox",
            case,
            &["sh", "-c", &shell],
            self.root,
            Duration::from_secs(seconds),
        );
        let status = match code {
            -1 => "timeout",
            0 if matches!(suite, "iozone" | "unixbench" | "libcbench")
                || (suite == "lmbench" && command.contains("lat_proc -P 1 exec")) =>
            {
                "reported"
            }
            0 => "pass",
            _ => "fail",
        };
        record(case, status, Some(code));
        clean
    }

    fn whole_script(&self, suite: &str, group: &str, seconds: u64) -> bool {
        let script = self.path(&format!("{suite}_testcode.sh"));
        if !axstd::fs::metadata(&script).is_ok_and(|meta| meta.is_file() && meta.len() != 0) {
            println!("[test_runner] missing or empty suite script {script}");
            return true;
        }
        // The raw script supplies the authoritative individual result lines.
        let (code, clean) = crate::test_elf_runner::run_tracked_elf(
            self.busybox,
            "busybox",
            group,
            &["sh", &script],
            self.root,
            Duration::from_secs(seconds),
        );
        println!("[test_runner] {group}: shell exit {code}");
        clean
    }

    fn basic(&self) -> bool {
        let Some(script) = self.original("basic/run-all.sh") else {
            return true;
        };
        let Some((tests, _)) = script
            .split_once("tests=\"")
            .and_then(|(_, tail)| tail.split_once('"'))
        else {
            println!("[test_runner] cannot read original basic test list");
            return true;
        };
        let cases: Vec<_> = tests.split_whitespace().collect();
        for case in &cases {
            plan(case);
        }
        let cwd = self.path("basic");
        cases
            .iter()
            .all(|case| self.direct(case, &format!("basic/{case}"), &[], &cwd, 30, false))
    }

    fn libctest(&self) -> bool {
        let mut cases = Vec::new();
        let static_script = self.original("run-static.sh");
        let dynamic_script = self.original("run-dynamic.sh");
        for (prefix, script) in [("static", &static_script), ("dynamic", &dynamic_script)] {
            for line in script.iter().flat_map(|text| text.lines()) {
                let Some(args) = line.trim().strip_prefix("./runtest.exe ") else {
                    continue;
                };
                let args: Vec<_> = args.split_whitespace().collect();
                if let Some(name) = args.last() {
                    let case = format!("{prefix}-{name}");
                    plan(&case);
                    cases.push((case, args));
                }
            }
        }
        // Use each invocation from the original scripts so the last child
        // cannot hide failures earlier in the static or dynamic script.
        let phase = option_env!("ALVENX_LIBCTEST_PHASE");
        let after = option_env!("ALVENX_LIBCTEST_AFTER");
        let first = match after {
            Some(case) => match cases.iter().position(|(name, _)| name == case) {
                Some(index) => index + 1,
                None => {
                    println!("[test_runner] unknown libctest case {case}");
                    return true;
                }
            },
            None => 0,
        };
        cases[first..].iter().all(|(case, args)| {
            if phase
                .is_some_and(|phase| case.split_once('-').map(|(prefix, _)| prefix) != Some(phase))
            {
                return true;
            }
            self.direct(case, "runtest.exe", args, self.root, 15, false)
        })
    }

    fn command_script(&self, suite: &str, seconds: u64) -> bool {
        let Some(script) = self.original(&format!("{suite}_testcode.sh")) else {
            return true;
        };
        let mut cases = Vec::new();
        let mut index = 0;
        for line in script.lines().map(str::trim) {
            let case = match suite {
                "iozone" if line.starts_with("./iozone ") => Some(command_id(index)),
                "lmbench" if line.starts_with("./lmbench_all ") => Some(command_id(index)),
                "unixbench" => line
                    .split_once("print \"Unixbench ")
                    .and_then(|(_, rest)| rest.split_whitespace().next())
                    .map(String::from),
                "libcbench" if line == "./libc-bench" => Some(command_id(index)),
                _ => None,
            };
            if case.is_some() {
                index += 1;
            } else if suite != "lmbench"
                || !line.starts_with("./busybox mkdir ")
                    && !line.starts_with("./busybox touch ")
                    && line != "cp hello /tmp"
            {
                continue;
            }
            cases.push((case, line));
        }
        for (case, _) in &cases {
            if let Some(case) = case {
                plan(case);
            }
        }
        for (case, line) in cases {
            let clean = match case {
                Some(case) => self.shell_case(suite, &case, line, seconds),
                None => {
                    let (code, clean) = crate::test_elf_runner::run_tracked_elf(
                        self.busybox,
                        "busybox",
                        "setup",
                        &["sh", "-c", line],
                        self.root,
                        Duration::from_secs(15),
                    );
                    println!("[test_runner] {suite} setup exit {code}: {line}");
                    clean
                }
            };
            if !clean {
                return false;
            }
        }
        true
    }

    fn ltp(&self) -> bool {
        // The stock umbrella script also visits helper and security regression
        // executables. Select reviewed conformance cases by actual basename.
        let selected = option_env!("ALVENX_LTP_CASES").unwrap_or(DEFAULT_LTP);
        let cases: Vec<_> = selected
            .split(',')
            .filter_map(|entry| {
                let (name, seconds) = entry.split_once(':')?;
                if name.is_empty() || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    return None;
                }
                let timeout = seconds.parse::<u64>().ok()?;
                (timeout != 0).then_some((name, timeout))
            })
            .collect();
        for (case, _) in &cases {
            plan(case);
        }
        cases.iter().all(|(case, seconds)| {
            self.direct(
                case,
                &format!("ltp/testcases/bin/{case}"),
                &[],
                self.root,
                *seconds,
                true,
            )
        })
    }

    fn run(&self, suite: &str, group: &str) -> bool {
        match suite {
            "basic" => self.basic(),
            "libctest" => self.libctest(),
            "ltp" => self.ltp(),
            "iozone" => self.command_script(suite, 90),
            "unixbench" => self.command_script(suite, 90),
            "lmbench" => self.command_script(suite, 120),
            "libcbench" => self.command_script(suite, 180),
            "busybox" => {
                if let Some(commands) = self.original("busybox_cmd.txt") {
                    for (index, _) in commands
                        .lines()
                        .filter(|line| !line.trim().is_empty())
                        .enumerate()
                    {
                        plan(&command_id(index));
                    }
                }
                self.whole_script(suite, group, 90)
            }
            "lua" => {
                if let Some(script) = self.original("lua_testcode.sh") {
                    for case in script
                        .lines()
                        .filter_map(|line| line.trim().strip_prefix("./test.sh "))
                    {
                        plan(case.trim());
                    }
                }
                self.whole_script(suite, group, 60)
            }
            suite => {
                let (cases, seconds): (&[&str], _) = match suite {
                    "cyclictest" => (
                        &["NO_STRESS_P1", "NO_STRESS_P8", "STRESS_P1", "STRESS_P8"],
                        90,
                    ),
                    "netperf" => (
                        &["UDP_STREAM", "TCP_STREAM", "UDP_RR", "TCP_RR", "TCP_CRR"],
                        90,
                    ),
                    "iperf" => (
                        &[
                            "BASIC_UDP",
                            "BASIC_TCP",
                            "PARALLEL_UDP",
                            "PARALLEL_TCP",
                            "REVERSE_UDP",
                            "REVERSE_TCP",
                        ],
                        60,
                    ),
                    _ => return true,
                };
                for case in cases {
                    plan(case);
                }
                self.whole_script(suite, group, seconds)
            }
        }
    }
}

fn setup_environment(root: &str) {
    // The image entries refer to these paths, but the disk only ships the
    // multicall binary below the selected libc root. Keep aliases in RAM.
    let fs = crate::memfs::FileSystem::default();
    for dir in [
        "/bin",
        "/etc",
        "/tmp",
        "/var/tmp",
        "/code/lmbench_src/bin/build",
    ] {
        if let Err(err) = fs.create_dir(dir) {
            println!("[test_runner] cannot prepare {dir}: {err:?}");
        }
    }
    for (path, data) in [
        (
            "/etc/passwd",
            "root:x:0:0:root:/:/bin/sh\nnobody:x:65534:65534:nobody:/nonexistent:/bin/sh\n",
        ),
        ("/etc/group", "root:x:0:\nnogroup:x:65534:\n"),
    ] {
        if !fs.exists(path) {
            if let Err(err) = fs.write_at(path, Some(0), data.as_bytes()) {
                println!("[test_runner] cannot prepare {path}: {err:?}");
            }
        }
    }
    let busybox = format!("{root}/busybox");
    let _ = fs.create_symlink(&busybox, "/busybox");
    for applet in [
        "busybox", "sh", "sleep", "ls", "cp", "sort", "cat", "rm", "touch", "mkdir", "grep", "wc",
        "awk", "basename", "true",
    ] {
        let _ = fs.create_symlink(&busybox, &format!("/bin/{applet}"));
    }
    let _ = fs.create_symlink(
        &format!("{root}/lmbench_all"),
        "/code/lmbench_src/bin/build/lmbench_all",
    );
}

pub fn run_all_tests() {
    let libc = option_env!("ALVENX_TEST_ABI").unwrap_or("glibc");
    let root = match libc {
        "glibc" => "/glibc",
        "musl" => "/musl",
        _ => {
            println!("[test_runner] unsupported libc selection {libc}");
            return;
        }
    };
    let Some(busybox) = axstd::fs::read(&format!("{root}/busybox"))
        .ok()
        .filter(|data| data.starts_with(b"\x7fELF"))
    else {
        println!("[test_runner] missing BusyBox for {libc}");
        return;
    };
    setup_environment(root);
    crate::trace::set_verbose(option_env!("ALVENX_TEST_TRACE") == Some("1"));
    let selected = option_env!("ALVENX_TEST_SUITES");
    let runner = Suite {
        root,
        busybox: &busybox,
    };
    println!("[test_runner] RV64 original disk suite ABI={libc} filter={selected:?}");
    for suite in SUITE_NAMES {
        if selected.is_some_and(|list| !list.split(',').any(|name| name == *suite)) {
            continue;
        }
        let group = format!("{suite}-{libc}");
        println!("#### OS COMP TEST GROUP START {group} ####");
        let clean = runner.run(suite, &group);
        if !clean {
            println!(
                "[test_runner] {group}: session cleanup incomplete; stopping remaining groups"
            );
            return;
        }
        println!("#### OS COMP TEST GROUP END {group} ####");
    }
    println!("[test_runner] all suites completed.");
}
