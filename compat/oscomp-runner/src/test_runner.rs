//! Runs the competition image's glibc or musl suite entries.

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

// Ordinary RV64 syscall regression set available in both contest directories.
#[cfg(target_arch = "riscv64")]
const DEFAULT_LTP: &str = concat!(
    "fork01:60,getpid01:60,getpid02:60,stat01:60,stat02:60,stat03:60,chdir04:60,close01:60,",
    "close02:60,dup01:60,dup02:60,dup03:60,dup04:60,dup05:60,dup06:60,dup07:60,",
    "dup201:60,dup202:60,dup203:60,dup204:60,dup205:60,dup206:60,dup207:60,dup3_01:60,",
    "dup3_02:60,fstat02:60,fstat03:60,getegid01:60,getegid02:60,geteuid01:60,geteuid02:60,getgid01:60,",
    "getgid03:60,getppid01:60,getppid02:60,getuid01:60,getuid03:60,mkdir02:60,mkdir03:60,mkdir04:60,",
    "mkdir05:60,open01:60,open02:60,open03:60,open04:60,open06:60,open07:60,open08:60,",
    "open09:60,open10:60,open11:60,pipe01:60,pipe02:60,pipe03:60,pipe06:60,pipe07:60,",
    "pipe08:60,pipe10:60,pipe11:60,pipe12:60,pipe13:60,pipe14:60,pipe15:60,pipe2_01:60,",
    "pipe2_02:60,pipe2_04:60,preadv01:60,preadv02:60,preadv201:60,preadv202:60,pwritev01:60,pwritev02:60,",
    "pwritev201:60,pwritev202:60,read01:60,read02:60,read03:60,read04:60,times01:60,times03:60,",
    "umask01:60,uname01:60,uname02:60,unlink05:60,unlink07:60,unlink08:60,unlink09:60,write01:60,",
    "write02:60,write03:60,write04:60,write05:60,write06:60,",
    // File modes, ownership and descriptor metadata.
    "access01:60,faccessat01:60,chmod01:60,chmod03:60,chmod05:60,",
    "chmod06:60,fchmod01:60,fchmod02:60,fchmod03:60,fchmod04:60,",
    "fchmod05:60,chown01:60,chown02:60,chown03:60,chown04:60,",
    "chown05:60,fchown01:60,fchown02:60,fchown03:60,fchown04:60,",
    "fchown05:60,",
    // Pathnames, directory descriptors, and scalar and vectored file I/O.
    "fchdir01:60,getcwd01:60,getcwd02:60,getcwd03:60,link02:60,",
    "lseek01:60,lseek02:60,mkdirat01:60,readlink01:60,unlinkat01:60,",
    "rmdir01:60,symlink02:60,ftruncate01:60,ftruncate03:60,fdatasync01:60,",
    "pread01:60,pread02:60,pwrite01:60,pwrite02:60,pwrite03:60,",
    "readv01:60,readv02:60,writev01:60,writev02:60,",
    // Job control, credentials, resource limits and clocks.
    "getpgid01:60,getpgid02:60,getpgrp01:60,getsid01:60,setpgid01:60,",
    "setpgid02:60,getgroups01:60,getgroups03:60,setgroups01:60,setgroups02:60,",
    "setgroups03:60,setgroups04:60,getrlimit01:60,getrlimit02:60,getrlimit03:60,",
    "getpagesize01:60,getrusage01:60,clock_getres01:60,clock_gettime02:60,sched_getaffinity01:60,",
    "sched_getparam01:60,sched_getscheduler01:60,sched_getscheduler02:60,sched_get_priority_max02:60,sched_get_priority_min02:60,",
    "sched_yield01:60,",
    // Readiness, wait events, descriptor I/O and resource handling on the original disk.
    "epoll_create01:60,epoll_create02:60,epoll_ctl01:60,epoll_ctl02:60,epoll_ctl03:60,epoll_ctl04:60,",
    "epoll_ctl05:60,epoll_pwait01:60,epoll_pwait02:60,epoll_pwait03:180,epoll_pwait04:60,epoll_pwait05:60,",
    "epoll_wait01:60,epoll_wait02:180,epoll_wait03:60,epoll_wait04:60,epoll_wait05:60,epoll_wait07:60,",
    "eventfd01:60,eventfd02:60,eventfd03:60,eventfd04:60,eventfd05:60,timerfd02:60,",
    "timerfd_create01:60,pselect02:60,wait402:60,waitid01:60,waitid02:60,waitid03:60,",
    "waitid04:60,waitid05:60,waitid06:60,waitid07:60,waitid08:60,waitid09:60,",
    "waitid10:60,waitid11:60,waitpid01:60,waitpid03:60,waitpid04:60,exit_group01:60,",
    "fchmodat01:60,fchmodat02:60,fcntl05:60,fcntl08:60,fcntl12:60,readlinkat01:60,",
    "readlinkat02:60,sendfile02:60,sendfile03:60,sendfile04:60,sendfile05:60,sendfile06:60,",
    "sendfile07:60,sigaltstack02:60,utime06:60,utime07:60,clone01:60,vfork01:60,",
    "execve01:60,",
    // Descriptor ranges, pipe data movement, and readiness.
    "close_range02:90,poll01:60,splice01:90,splice02:120,splice03:90,splice04:90,splice05:90,",
    "tee01:90,tee02:90,memfd_create01:90,memfd_create02:90,",
    "vmsplice01:90,vmsplice02:90,vmsplice03:90,vmsplice04:90,",
    // Additional pathname, credential, signal, timer and descriptor regressions.
    "access02:60,access03:60,access04:60,chroot01:60,chroot02:60,chroot03:60,",
    "chroot04:60,creat01:60,creat03:60,creat04:60,creat05:60,creat06:60,",
    "creat07:60,creat08:60,fchmod06:60,fcntl02:60,fcntl03:60,fcntl04:60,",
    "fcntl13:60,fcntl15:60,fcntl27:60,fcntl29:60,fcntl30:60,fsync02:330,",
    "fsync03:60,getdents01:60,getdents02:60,getpriority01:60,getpriority02:60,gettid01:60,",
    "gettid02:60,gettimeofday01:60,gettimeofday02:60,lseek07:60,lseek11:60,lstat01:60,",
    "lstat02:60,mkdirat02:60,openat01:60,pwrite04:60,rename03:60,rename04:60,",
    "rename05:60,rename06:60,rename07:60,rename08:60,rename09:60,renameat201:60,renameat202:60,rmdir02:60,",
    "rmdir03:60,select01:60,select02:60,select03:60,select04:60,setgid01:60,",
    "setgid02:60,setgid03:60,setregid01:60,setregid02:60,setregid03:60,setregid04:60,",
    "setresgid02:60,setresgid03:60,setresuid01:60,setresuid02:60,setresuid03:60,setresuid04:60,",
    "setresuid05:60,setreuid01:60,setreuid02:60,setreuid03:60,setreuid04:60,setreuid05:60,",
    "setreuid06:60,setreuid07:60,signal01:60,signal02:60,signal03:60,signal04:60,",
    "signal05:60,sigpending02:60,ptrace01:90,prctl01:60,prctl03:90,",
    "statfs02:60,statfs03:60,statvfs02:60,statx02:60,",
    "statx03:60,symlink04:60,truncate02:60,truncate03:60,timerfd01:60,timerfd_gettime01:60,",
    "timerfd_settime01:60,fcntl11:60,fcntl19:60,fcntl20:60,fcntl21:60,epoll_wait06:60,",
    // UTS names, CPU and scheduling queries, interval timers, signals and executable access.
    "gethostname01:60,gethostname02:60,getdomainname01:60,sethostname01:60,sethostname02:60,sethostname03:60,",
    "setdomainname01:60,setdomainname02:60,setdomainname03:60,getresuid01:60,getresuid02:60,getresuid03:60,",
    "getresgid01:60,getresgid02:60,getresgid03:60,getcpu01:60,sysinfo01:60,sysinfo02:60,",
    "sched_get_priority_max01:60,sched_get_priority_min01:60,sched_getparam03:60,sched_setparam01:60,sched_setparam02:60,sched_setparam03:60,",
    "sched_setparam04:60,sched_setparam05:60,sched_setscheduler01:60,sched_setscheduler02:60,sched_setscheduler03:60,sched_setscheduler04:60,",
    "getitimer01:60,getitimer02:60,setitimer01:180,setitimer02:60,nanosleep01:180,nanosleep02:60,",
    "alarm02:60,alarm03:60,alarm05:60,alarm06:60,alarm07:60,sigaction01:60,",
    "sigaction02:60,sigsuspend01:60,sigprocmask01:60,tgkill01:60,tgkill02:60,utsname01:60,",
    "utsname02:60,utsname03:60,utsname04:60,execve02:60,execve03:60,execve04:60,",
    "execve05:60,",
    // System V shared memory and message queues on the original RV64 images.
    "shmat01:90,shmat02:90,shmctl01:90,shmctl02:90,shmctl03:90,shmctl04:90,",
    "shmctl06:90,shmctl07:90,shmdt01:90,shmdt02:90,shmget02:90,shmget03:90,",
    "shmget04:90,msgget01:90,msgget02:90,msgsnd01:90,msgsnd02:90,msgsnd05:90,",
    "msgsnd06:90,msgrcv01:90,msgrcv02:90,msgrcv05:90,msgrcv06:90,msgrcv07:90,",
    "msgctl01:90,msgctl02:90,msgctl03:90,msgctl04:90,msgctl05:90,msgctl06:90,",
    // Descriptor, filesystem, credential, timer and scheduling semantics.
    "fsync01:330,fsync04:330,fstatfs01:90,fstatfs02:90,lchown01:90,lchown02:90,",
    "utime01:90,utime02:90,utime03:90,utime04:90,utime05:90,utimensat01:90,",
    "utimes01:90,setfsuid01:90,setfsuid02:90,setfsuid03:90,setfsgid01:90,setfsgid02:90,",
    "chmod07:90,statfs01:90,socketpair01:90,socketpair02:90,clock_nanosleep01:90,clock_nanosleep02:90,",
    "clock_nanosleep03:90,clock_nanosleep04:90,fpathconf01:90,pathconf01:90,pathconf02:90,readlink03:90,",
    "getrandom01:90,getrandom02:90,getrandom03:90,posix_fadvise01:90,posix_fadvise02:90,posix_fadvise03:90,",
    "posix_fadvise04:90,sched_rr_get_interval02:90,sched_rr_get_interval03:90,fcntl26:90,signalfd01:90,signalfd4_01:90,",
    "signalfd4_02:90,",
    // IPC allocation, atomic semop and memory-mapping regressions.
    "semget01:90,semget02:90,semctl01:90,semctl02:90,semctl03:90,semctl04:90,",
    "semctl05:90,semctl07:90,semctl08:90,semctl09:90,semop01:90,semop02:90,",
    "semop03:90,semop04:90,semget05:90,msgget03:90,msync01:90,setpgid03:90,",
    // Robust ownership hand-off and private wait/wake through the original executables.
    "get_robust_list01:90,set_robust_list01:90,futex_wait01:90,futex_wake01:90,",
    // File allocation, range copy, and write limits.
    "fallocate01:90,fallocate02:90,fallocate03:90,copy_file_range01:180,copy_file_range02:180,",
    "copy_file_range03:90,setrlimit01:90,",
    // Address-space lifecycle, page residency, and memory locking.
    "brk01:90,brk02:90,mmap01:90,mmap02:90,mmap03:90,mmap04:90,",
    "mmap05:90,mmap06:90,mmap08:90,mmap09:90,mmap10:90,mmap12:90,",
    "mmap13:90,mmap17:90,mmap20:90,munmap01:90,munmap03:90,madvise01:90,",
    "madvise02:90,madvise03:90,mincore02:90,mincore03:90,mincore04:90,mlock01:90,",
    "mlock02:90,mlock05:90,mlock201:90,mlock202:90,mlock203:90,munlock01:90,",
    "munlock02:90,mremap01:120,mremap02:90,mremap03:90,mremap04:90,mremap05:90,",
    "mlockall01:90,mlockall02:90,mlockall03:90,munlockall01:90,",
    // Official System V IPC namespace invocations, with a stable label per argument set.
    "shmnstest_none=shmnstest -m none:60,shmnstest_clone=shmnstest -m clone:60,",
    "shmnstest_unshare=shmnstest -m unshare:60,shmem_2nstest_none=shmem_2nstest -m none:60,",
    "shmem_2nstest_clone=shmem_2nstest -m clone:60,shmem_2nstest_unshare=shmem_2nstest -m unshare:60,",
    "shm_comm:60,mesgq_nstest_none=mesgq_nstest -m none:60,",
    "mesgq_nstest_clone=mesgq_nstest -m clone:60,mesgq_nstest_unshare=mesgq_nstest -m unshare:60,",
    "msg_comm:60,sem_nstest_none=sem_nstest -m none:60,",
    "sem_nstest_clone=sem_nstest -m clone:60,sem_nstest_unshare=sem_nstest -m unshare:60,",
    "sem_comm:60",
);
#[cfg(not(target_arch = "riscv64"))]
const DEFAULT_LTP: &str = "fork01:30,getpid01:30,getpid02:30,stat01:30,stat02:30,stat03:30";

struct Suite<'a> {
    root: &'a str,
    busybox: &'a [u8],
}

fn read_text(path: &str) -> Option<String> {
    let bytes = axstd::fs::read(path).ok()?;
    String::from_utf8(bytes).ok()
}

// RUNNER_ONLY also accepts the suite/case syntax used by the architecture
// smoke tests. ALVENX_TEST_SUITES can restrict the suite list independently.
fn selects_case(suite: &str, case: &str) -> bool {
    let Some(spec) = option_env!("RUNNER_ONLY").map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    spec.split(',').map(str::trim).any(|item| {
        if let Some((group, test)) = item.split_once('/') {
            group == suite && (test == "*" || test == case)
        } else {
            item == suite || item == case
        }
    })
}

fn basic_list(script: &str) -> Option<&str> {
    let (_, tail) = script.split_once("tests=\"")?;
    let (tests, _) = tail.split_once('"')?;
    Some(tests)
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
        if ltp {
            println!("RUN LTP CASE {name}");
        }
        let (code, clean) = crate::test_elf_runner::run_tracked_elf(
            elf,
            name,
            case,
            args,
            cwd,
            Duration::from_secs(seconds),
        );
        if ltp {
            // The disk's ltp_testcode.sh uses this closing marker for every
            // exit code. The public judge obtains the counts from guest stdout.
            println!("FAIL LTP CASE {name} : {code}");
        }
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
        let Some(tests) = basic_list(&script) else {
            println!("[test_runner] cannot read original basic test list");
            return true;
        };
        let cases: Vec<_> = tests
            .split_whitespace()
            .filter(|case| selects_case("basic", case))
            .collect();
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

    // lat_proc calls execve("/tmp/hello") directly. Contest images distribute
    // the hello applet as a shell command without a shebang, and only copy it
    // after the exec benchmark. Use the shipped multicall ELF as interpreter
    // for that exact applet; never substitute a different timed program.
    fn prepare_lmbench_exec(&self) -> bool {
        let source = self.path("hello");
        let Some(helper) = read_text(&source) else {
            return false;
        };
        if helper.trim() != r#"/code/lmbench_src/bin/build/lmbench_all hello "$@""# {
            println!("[test_runner] unexpected lmbench helper format at {source}");
            return false;
        }
        let fs = crate::memfs::FileSystem::default();
        let path = "/tmp/hello";
        let interpreter = self.path("lmbench_all");
        let script = format!("#!{interpreter} hello\n");
        if fs.exists(path) && fs.truncate(path, 0).is_err() {
            return false;
        }
        if fs.write_at(path, Some(0), script.as_bytes()).is_err() {
            return false;
        }
        fs.set_mode(path, 0o755);
        println!("[test_runner] supplied {path} from {source} using {interpreter} hello");
        true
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
            } else {
                let heading = (line.starts_with("echo ") || line.starts_with("./busybox echo "))
                    && !line.contains("#### OS COMP TEST GROUP ");
                let setup = suite == "lmbench"
                    && (line.starts_with("./busybox mkdir ")
                        || line.starts_with("./busybox touch ")
                        || line == "cp hello /tmp");
                if !heading && !setup {
                    continue;
                }
            }
            cases.push((case, line));
        }
        for (case, _) in &cases {
            if let Some(case) = case {
                plan(case);
            }
        }
        for (case, line) in cases {
            let seconds = if suite == "lmbench" {
                // On RV64 the four lat_fs file sizes and eight lat_ctx process
                // counts each run their own calibration within one command.
                let default = match line.split_whitespace().nth(1) {
                    Some("lat_fs" | "lat_ctx") => 360,
                    _ => seconds,
                };
                option_env!("ALVENX_LMBENCH_TIMEOUT")
                    .and_then(|value| value.parse().ok())
                    .filter(|&value| value != 0)
                    .unwrap_or(default)
            } else {
                seconds
            };
            let clean = match case {
                Some(case) if suite == "lmbench" && matches!(
                    line.strip_prefix("./lmbench_all lat_proc -P 1 "), Some("exec" | "shell")
                ) => {
                    // The original script copies its plain shell launcher
                    // immediately before the shell case. Let ash interpret that
                    // copy via its normal /proc/self/exe fallback.
                    if line.ends_with(" exec") && !self.prepare_lmbench_exec() {
                        record(&case, "fail", None);
                        continue;
                    }
                    // The timed fork child closes stdout and its parent ignores
                    // exec errors. Check the same input once with stdout open.
                    let (code, clean) = crate::test_elf_runner::run_tracked_elf(
                        self.busybox, "busybox", "setup", &["sh", "-c", "exec /tmp/hello"],
                        self.root, Duration::from_secs(15),
                    );
                    println!("[test_runner] exec /tmp/hello returned {code}");
                    if !clean {
                        return false;
                    }
                    if code != 0 {
                        record(&case, "fail", Some(code));
                        continue;
                    }
                    self.shell_case(suite, &case, line, seconds)
                }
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
        let cases: Vec<_> = ltp_cases()
            .filter(|(label, executable, _, _)| {
                selects_case("ltp", label) || selects_case("ltp", executable)
            })
            .collect();
        for (label, _, _, _) in &cases { plan(label); }
        cases.iter().all(|(label, executable, args, seconds)| {
            self.direct(label, &format!("ltp/testcases/bin/{executable}"), args,
                self.root, *seconds, true)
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

fn ltp_cases() -> impl Iterator<Item = (&'static str, &'static str, Vec<&'static str>, u64)> {
    // The stock umbrella script also visits helper and security regression
    // executables. Select reviewed conformance cases by actual basename.
    let selected = option_env!("ALVENX_LTP_CASES").unwrap_or(DEFAULT_LTP);
    // Plain "name:seconds" selects an ELF. A named invocation can include
    // arguments, e.g. "isolation=sem_nstest -m unshare:60".
    selected.split(',').filter_map(|entry| {
        let (spec, seconds) = entry.rsplit_once(':')?;
        let seconds = seconds.parse::<u64>().ok()?;
        let (label, command) = spec.split_once('=').unwrap_or((spec, spec));
        let mut words = command.split_ascii_whitespace();
        let executable = words.next()?;
        let valid_name = |name: &str| {
            !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        };
        if seconds == 0 || !valid_name(label) || !valid_name(executable) {
            return None;
        }
        Some((label, executable, words.collect::<Vec<_>>(), seconds))
    })
}

fn selects_suite(suite: &str, root: &str) -> bool {
    if selects_case(suite, suite) {
        return true;
    }
    match suite {
        "basic" => read_text(&format!("{root}/basic/run-all.sh"))
            .as_deref()
            .and_then(basic_list)
            .is_some_and(|tests| tests.split_whitespace().any(|case| selects_case(suite, case))),
        "ltp" => ltp_cases().any(|(label, executable, _, _)| {
            selects_case(suite, label) || selects_case(suite, executable)
        }),
        _ => false,
    }
}

fn setup_environment(root: &str) -> Vec<(String, String)> {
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
            "root:x:0:0:root:/:/bin/sh\ndaemon:x:1:1:daemon:/usr/sbin:/bin/false\nnobody:x:65534:65534:nobody:/nonexistent:/bin/sh\n",
        ),
        ("/etc/group", "root:x:0:\ndaemon:x:1:\nnogroup:x:65534:\n"),
    ] {
        if !fs.exists(path) {
            if let Err(err) = fs.write_at(path, Some(0), data.as_bytes()) {
                println!("[test_runner] cannot prepare {path}: {err:?}");
            }
        }
    }
    let mut created = Vec::new();
    let mut add_alias = |target: &str, link: &str| {
        if fs.create_symlink(target, link) {
            created.push((String::from(link), String::from(target)));
        }
    };
    let busybox = format!("{root}/busybox");
    add_alias(&busybox, "/busybox");
    for applet in [
        "busybox", "sh", "sleep", "ls", "cp", "sort", "cat", "rm", "touch", "mkdir", "grep", "wc",
        "awk", "basename", "true", "mkfs.vfat", "mkfs.ext2", "losetup",
    ] {
        add_alias(&busybox, &format!("/bin/{applet}"));
    }
    add_alias(&format!("{root}/lmbench_all"), "/code/lmbench_src/bin/build/lmbench_all");
    created
}

fn run_directory(libc: &str, switch_directory: bool) -> bool {
    let root = if libc == "musl" { "/musl" } else { "/glibc" };
    let Some(busybox) = axstd::fs::read(&format!("{root}/busybox"))
        .ok()
        .filter(|data| data.starts_with(b"\x7fELF"))
    else {
        println!("[test_runner] missing BusyBox for {libc}");
        return false;
    };
    let aliases = setup_environment(root);
    crate::trace::set_verbose(option_env!("ALVENX_TEST_TRACE") == Some("1"));
    let selected = option_env!("ALVENX_TEST_SUITES");
    let legacy = option_env!("RUNNER_ONLY");
    let runner = Suite {
        root,
        busybox: &busybox,
    };
    let arch = if cfg!(target_arch = "loongarch64") { "LoongArch64" } else { "RV64" };
    println!("[test_runner] {arch} original disk suite ABI={libc} filter={selected:?}");
    if let Some(spec) = legacy.map(str::trim).filter(|s| !s.is_empty()) {
        println!("[test_runner] RUNNER_ONLY={spec} (subset mode)");
    }
    for suite in SUITE_NAMES {
        if selected.is_some_and(|list| !list.split(',').any(|name| name == *suite))
            || !selects_suite(suite, root)
        {
            continue;
        }
        let group = format!("{suite}-{libc}");
        println!("#### OS COMP TEST GROUP START {group} ####");
        let clean = runner.run(suite, &group);
        if !clean {
            println!(
                "[test_runner] {group}: session cleanup incomplete; stopping remaining groups"
            );
            return false;
        }
        println!("#### OS COMP TEST GROUP END {group} ####");
    }
    if switch_directory {
        let fs = crate::memfs::FileSystem::default();
        for (link, target) in aliases {
            if fs.read_link(&link).as_deref() == Some(target.as_str()) {
                fs.remove_file(&link);
            }
        }
    }
    true
}

pub fn run_all_tests() -> bool {
    let default_abi = if cfg!(has_user_trap) { "both" } else { "glibc" };
    let abis: &[&str] = match option_env!("ALVENX_TEST_ABI").unwrap_or(default_abi) {
        "both" => &["glibc", "musl"],
        "glibc" => &["glibc"],
        "musl" => &["musl"],
        other => {
            println!("[test_runner] unsupported libc selection {other}");
            return false;
        }
    };
    for (index, &abi) in abis.iter().enumerate() {
        if !run_directory(abi, index + 1 < abis.len()) {
            return false;
        }
    }
    println!("[test_runner] all suites completed.");
    true
}
