#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""生成《ArceOS / oscomp-runner 内核实现说明》。

用法::

    python3 tools/gen_kernel_doc.py                     # -> docs/kernel-internals.md
    python3 tools/gen_kernel_doc.py --out /tmp/k.md     # 指定输出
    python3 tools/gen_kernel_doc.py --stdout            # 只打到标准输出
    python3 tools/gen_kernel_doc.py --results /tmp/make-run-rv.log
                                                        # 用真实 QEMU 日志填"实测结果"

设计原则
--------
1. **事实靠扫描**：模块清单、源文件规模、syscall 常量与分发分类、测试套件名、
   构建目标、git commit、产物大小，全部从仓库里读出来。代码改了，文档跟着变。
2. **叙述靠人写**：为什么这么设计、踩过哪些坑，写在下面的 ``SECTION_*`` 函数里。
3. 只用 Python 标准库，``python3 tools/gen_kernel_doc.py`` 直接可跑。
"""

import argparse
import re
import subprocess
import sys
import unicodedata
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

RUNNER = ROOT / "compat" / "oscomp-runner"
SYSCALL_RS = RUNNER / "src" / "syscall.rs"
TEST_RUNNER_RS = RUNNER / "src" / "test_runner.rs"
MAKEFILE = ROOT / "Makefile"
PLATCONFIG = ROOT / "platconfig" / "riscv64-qemu-virt.toml"
AXSTD = ROOT / "arceos" / "ulib" / "axstd"

CJK_RE = re.compile(r"[\u4e00-\u9fff]")


# ============================================================
# 基础工具
# ============================================================


def read(path):
    """读文本文件；不存在时返回空串（让文档生成对删减文件有韧性）。"""
    try:
        return Path(path).read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""


def loc(path):
    """统计一个文件的行数（不存在算 0）。"""
    text = read(path)
    if not text:
        return 0
    return text.count("\n") + (0 if text.endswith("\n") else 1)


def rust_loc(dir_path):
    """统计目录下所有 .rs 的行数。"""
    total = 0
    for f in sorted(Path(dir_path).rglob("*.rs")):
        total += loc(f)
    return total


def _k(n):
    """把行数写成 `11.6k` 这种紧凑形式。"""
    return "%.1fk" % (n / 1000.0) if n >= 1000 else str(n)


def fmt_bytes(n):
    if n is None:
        return "不存在"
    if n < 1024:
        return "%d B" % n
    v = float(n)
    for unit in ("KiB", "MiB", "GiB", "TiB"):
        v /= 1024.0
        if v < 1024 or unit == "TiB":
            return "%.1f %s" % (v, unit)
    return "%d B" % n


def code_block(text, lang=""):
    return "```%s\n%s\n```\n" % (lang, text.rstrip("\n"))


def display_width(s):
    """终端显示宽度：CJK / 全角字符算 2 列。"""
    return sum(2 if unicodedata.east_asian_width(c) in "WF" else 1 for c in s)


DIAGRAM_WIDTH = 69


def boxed(lines, width=DIAGRAM_WIDTH, top_tee="", bottom_tee=""):
    """把几行文字放进一个按显示宽度对齐的 Unicode 方框。"""

    def border(left, right, tee):
        if not tee:
            return left + "\u2500" * width + right
        mid = width // 2
        return left + "\u2500" * mid + tee + "\u2500" * (width - mid - 1) + right

    out = [border("\u250c", "\u2510", top_tee)]
    for text in lines:
        pad = width - 1 - display_width(text)
        if pad < 0:
            raise ValueError("boxed(): 内容超出框宽 %d 列：%r" % (width, text))
        out.append("\u2502 " + text + " " * pad + "\u2502")
    out.append(border("\u2514", "\u2518", bottom_tee))
    widths = {display_width(l) for l in out}
    assert len(widths) == 1, "boxed(): 行宽不一致 %s" % widths
    return "\n".join(out)


def connector(text, width=DIAGRAM_WIDTH):
    """画一条从方框底边引出的竖线，右侧跟一句说明。"""
    return " " * (width // 2 + 1) + "\u2502 " + text


def md_table(headers, rows):
    out = ["| " + " | ".join(headers) + " |",
           "|" + "|".join(["---"] * len(headers)) + "|"]
    for row in rows:
        out.append("| " + " | ".join(str(c) for c in row) + " |")
    return "\n".join(out) + "\n"


def git_info():
    def run(*args):
        try:
            return subprocess.run(
                ["git", "-C", str(ROOT)] + list(args),
                capture_output=True, text=True, check=False,
            ).stdout.strip()
        except OSError:
            return ""

    files = run("ls-files")
    return {
        "commit": run("rev-parse", "--short", "HEAD") or "unknown",
        "subject": run("log", "-1", "--format=%s") or "unknown",
        "tracked": len(files.splitlines()) if files else 0,
        "dirty": bool(run("status", "--porcelain")),
    }


# ============================================================
# 扫描器：把"事实"从代码里读出来
# ============================================================


def scan_modules():
    """arceos/modules/* 的清单：名字、行数、src/lib.rs 的第一行文档注释。"""
    mods = []
    base = ROOT / "arceos" / "modules"
    if not base.is_dir():
        return mods
    for d in sorted(base.iterdir()):
        if not d.is_dir():
            continue
        purpose = ""
        for line in read(d / "src" / "lib.rs").splitlines():
            s = line.strip()
            if s.startswith("//!"):
                purpose = s[3:].strip()
                if purpose:
                    break
        mods.append({"name": d.name, "loc": rust_loc(d), "purpose": purpose})
    return mods


def scan_custom_kernel_patches():
    """找出 arceos/ 下带中文注释的 Rust 文件——它们是相对上游的定制改动点。"""
    patches = []
    for f in sorted((ROOT / "arceos").rglob("*.rs")):
        text = read(f)
        if not text or not CJK_RE.search(text):
            continue
        marks = [ln.strip() for ln in text.splitlines() if "阶段" in ln]
        patches.append({
            "path": str(f.relative_to(ROOT)),
            "loc": text.count("\n") + 1,
            "marks": marks,
            "stage_lines": len(marks),
        })
    return patches


SYS_CONST_RE = re.compile(r"pub const (SYS_[A-Z0-9_]+)\s*:\s*usize\s*=\s*(\d+);")


def scan_syscalls():
    """syscall.rs 里所有 `pub const SYS_xxx: usize = N;`。"""
    out = {}
    for name, num in SYS_CONST_RE.findall(read(SYSCALL_RS)):
        out[name] = int(num)
    return out


def _clean_category(title):
    """把源码注释整理成干净的分类名；不像分类名的返回 None。"""
    t = re.sub(r"^阶段\s*\d+\s*[:：]?\s*", "", title).strip()
    t = t.rstrip(".。:：,，").strip()
    if not t or len(t) > 60 or not re.match(r"^[A-Z][A-Za-z0-9 /&_+-]*$", t):
        return None
    return t


def scan_dispatch_categories():
    """解析 syscall 分发的 match 分支，按代码里的 `// 分类` 注释分组。

    返回 [(category, [SYS_NAME, ...]), ...]，顺序与源码一致。
    """
    src = read(SYSCALL_RS)
    start = src.find("let result = match sys_num {")
    if start < 0:
        return []
    body = src[start:]
    end = body.find("\n        _ =>")
    if end > 0:
        body = body[:end]

    arms = []
    current = "未分类"
    for line in body.splitlines():
        stripped = line.strip()
        if stripped.startswith("//"):
            title = _clean_category(stripped.lstrip("/").strip())
            if title:
                current = title
            continue
        if "=>" not in line:
            continue
        lhs, rhs = line.split("=>", 1)
        names = re.findall(r"SYS_[A-Z0-9_]+", lhs)
        if names:
            arms.append((current, names, rhs))

    # 分类以注释为骨架，但按分发目标纠偏：凡是调到 `crate::net::*` 的都算 Network，
    # 免得 `socketpair` 因为写在 Other 段落里被归错类。
    order, groups = [], {}
    for cat, names, rhs in arms:
        if "crate::net::" in rhs:
            cat = "Network"
        if cat not in groups:
            groups[cat] = []
            order.append(cat)
        groups[cat].extend(names)
    return [(c, groups[c]) for c in order]


ARRAY_RE = r"const %s:\s*&\[&str\]\s*=\s*&\[(.*?)\];"


def scan_suite_names():
    src = read(TEST_RUNNER_RS)
    suites = re.search(ARRAY_RE % "SUITE_NAMES", src, re.S)
    basics = re.search(ARRAY_RE % "BASIC_TESTS", src, re.S)

    def pick(m):
        return re.findall(r'"([^"]+)"', m.group(1)) if m else []

    return pick(suites), pick(basics)


def scan_make_targets():
    """Makefile 顶层目标名（`foo:` 形式，忽略变量赋值）。"""
    names = []
    for line in read(MAKEFILE).splitlines():
        m = re.match(r"^([A-Za-z][A-Za-z0-9_-]*):(?!=)", line)
        if m:
            names.append(m.group(1))
    seen, out = set(), []
    for n in names:
        if n not in seen:
            seen.add(n)
            out.append(n)
    return out


def scan_loc_table():
    """三块代码的规模：内核模块 / axstd / oscomp-runner。"""
    rows = []
    mods = ROOT / "arceos" / "modules"
    if mods.is_dir():
        rows.append(("arceos/modules（ArceOS 内核模块）", rust_loc(mods)))
    if AXSTD.is_dir():
        rows.append(("arceos/ulib/axstd（std 兼容层）", rust_loc(AXSTD)))
    if RUNNER.is_dir():
        rows.append(("compat/oscomp-runner（内核胶水层）", rust_loc(RUNNER)))
    vd = ROOT / "compat" / "virtio-drivers"
    if vd.is_dir():
        rows.append(("compat/virtio-drivers（驱动补丁）", rust_loc(vd)))
    return rows


def scan_runner_files():
    out = []
    for f in sorted((RUNNER / "src").rglob("*")):
        if f.is_file() and f.suffix in (".rs", ".S", ".asm", ".ld"):
            out.append((str(f.relative_to(RUNNER)), loc(f)))
    return sorted(out, key=lambda x: -x[1])


def scan_artifacts():
    return {name: (ROOT / name).stat().st_size if (ROOT / name).is_file() else None
            for name in ("kernel-rv", "kernel-la", "sdcard-rv.img", "sdcard-la.img")}


def scan_platconfig():
    keys = ["max-cpu-num", "phys-memory-base", "phys-memory-size",
            "kernel-base-paddr", "kernel-base-vaddr", "phys-virt-offset",
            "timer-frequency"]
    text = read(PLATCONFIG)
    out = []
    for k in keys:
        m = re.search(r"^%s\s*=\s*([^\s#]+)" % re.escape(k), text, re.M)
        out.append((k, m.group(1) if m else "-"))
    return out


PASS_RE = re.compile(r"\[PASS\]\s+(\S+)\s+exited with code\s+(-?\d+)")
SKIP_RE = re.compile(r"\[SKIP\]\s+(.*)")
FAIL_RE = re.compile(r"\[FAIL\]\s+(.*)")
# 赛题 runner 的真实输出格式（见 `test_runner.rs`）：分组标记 + 每行 `[TRACE] ...`
START_RE = re.compile(r"#### OS COMP TEST GROUP START (\S+) ####")
END_RE = re.compile(r"#### OS COMP TEST GROUP END (\S+) ####")
TRACE_RE = re.compile(r"\[TRACE\]\s*(.*)$", re.M)
HANG_RE = re.compile(r"thread (\d+) entered: sepc=(\S+)")


def parse_results_log(path):
    """把一份 `make run-rv` 的串口日志归纳成可写进文档的结论。

    只依赖 `test_runner.rs` / `trace.rs` 里确实存在的输出格式；认不出关键结构就返回
    None，文档退回"内置实测快照"。
    """
    text = read(path)
    if not text:
        return None

    passed, skipped, failed = {}, [], []
    for name, rc in PASS_RE.findall(text):
        passed.setdefault(name, int(rc))
    for line in SKIP_RE.findall(text):
        item = line.strip()
        if item not in skipped:
            skipped.append(item)
    for line in FAIL_RE.findall(text):
        item = line.strip()
        if item not in failed:
            failed.append(item)

    # 最后一条 `[TRACE]` 日志就是挂死前系统最后做的事情
    traces = [m.strip() for m in TRACE_RE.findall(text)
              if "terminating" not in m and "killing" not in m]

    hang = HANG_RE.findall(text)
    started = [m for m in START_RE.findall(text)]
    finished = [m for m in END_RE.findall(text)]
    return {
        "log": str(path),
        "passed": passed,
        "skipped": skipped,
        "failed": failed,
        "last_trace": traces[-1] if traces else None,
        "trace_lines": len(traces),
        "suites_started": started,
        "suites_finished": finished,
        "hang_thread": hang[-1] if hang else None,
        "killed_by_timeout": "terminating on signal 15" in text,
    }


# ============================================================
# 叙述部分（人写的"为什么"，数字都是扫描出来的）
# ============================================================


def section_title(ctx):
    g = ctx["git"]
    arts = ctx["artifacts"]
    diagram = "\n".join([
        boxed(["用户态：官方赛题镜像 /sdcard 里的 glibc 程序",
               "  busybox sh、lua、libctest、cyclictest、ltp ...",
               "  + glibc 2.x（ld.so 动态链接，依赖 auxv / TLS / futex / 信号）"],
              bottom_tee="\u252c"),
        connector("ecall（%d 个 syscall）+ 页错误 + 定时器中断" % len(ctx["syscalls"])),
        boxed(["compat/oscomp-runner：内核态胶水层（%s 行）" % _k(ctx["loc"]["runner"]),
               "  trap/（trampoline、TrapContext、分发）  process.rs（PCB/线程组）",
               "  task.rs（信号/页错误/退出）      elf_loader.rs（PT_LOAD+auxv）",
               "  syscall.rs（%s 行，全部 syscall）    memfs/ext4_vfs/procfs/net" % _k(
                   ctx["syscall_loc"])],
              top_tee="\u2534", bottom_tee="\u252c"),
        connector("调用 axstd / axmm / axtask 的内核公开 API"),
        boxed(["arceos/modules：真正的内核（ArceOS）",
               "  axhal（页表/中断/定时器） axtask（TCB/调度） axmm（AddrSpace）",
               "  axfs（VFS） axnet（smoltcp） axdriver（virtio） axalloc axsync"],
              top_tee="\u2534"),
    ])
    return """# ArceOS / oscomp-runner 内核实现说明

> 本文由 `tools/gen_kernel_doc.py` 生成，生成时间 %s。
> 代码基线：`%s` — %s%s
> 文中的模块清单、syscall 表、文件规模、构建目标均由脚本扫描仓库得到；
> 结论性的"为什么/踩过的坑"部分来自实现注释与实测日志。

## 0. 一分钟版本

这个仓库做的事，一句话：**把 ArceOS（一个 unikernel 风格的 Rust 内核库）当成"内核框架"，
在它上面补齐了 Linux 的系统调用语义与进程抽象，使它能够直接运行官方赛题的 glibc 动态链接
用户态程序**（busybox、lua、libctest、cyclictest、ltp……）。

因此代码可以分成三层，改动量也几乎正好集中在这三层的边界上：

%s

关键数字：内核模块 %d 行；oscomp-runner（跑在内核态、但不是内核模块的胶水层）%d 行；
实现了 %d 个 `SYS_*` 常量、%d 个分发分支；用户态磁盘镜像 %s，内核产物 %s。
""" % (
        ctx["now"],
        g["commit"],
        g["subject"],
        "（工作区有未提交改动）" if g["dirty"] else "",
        code_block(diagram, "text"),
        ctx["loc"]["modules"],
        ctx["loc"]["runner"],
        len(ctx["syscalls"]),
        ctx["dispatch_count"],
        fmt_bytes(arts["sdcard-rv.img"]),
        fmt_bytes(arts["kernel-rv"]),
    )


def section_positioning(ctx):
    rows = [(name, "%d" % n) for name, n in ctx["loc_rows"]]
    return """
## 1. 项目定位：ArceOS 原本是什么，缺什么

ArceOS 是一个 **unikernel**：它把内核当成一组库（`arceos/modules/*`），应用和内核链接进同一个
地址空间、跑在同一个特权级（S-mode）里，没有系统调用、没有进程、没有用户态页表。它的强项是
组件齐全（页表、调度、VFS、smoltcp、virtio 驱动、分配器），弱项恰好是赛题需要的那部分：

%s

所以本项目**不是**"从零写一个内核"，而是"给一个 unikernel 装上 Linux 语义的外壳"。
分清下面三件事，后面所有设计就都好理解了：

| 层 | 目录 | 特权级 | 作用 | 改动性质 |
|---|---|---|---|---|
| 内核 | `arceos/modules/*` | S-mode | 页表、调度、VFS、驱动 | 少量定制（见 §2） |
| 内核胶水层 | `compat/oscomp-runner` | S-mode（和内核同地址空间） | 提供 Linux 语义：进程、信号、trap、syscall | 新增，主体工作量 |
| 用户态 | `/sdcard` 里的 glibc 程序 | U-mode | 赛题测试程序 | 原样运行，不改 |

> 注意：`compat/oscomp-runner` 虽然跑在内核态，但它**不是** `arceos/modules` 里的一个模块。
> 它是 `axstd` 的一个"应用"（`make -C arceos A=compat/oscomp-runner ...` 就是 ArceOS 的标准
> app 构建方式），只是这个 app 恰好实现了 trap 入口和 syscall 分发。

%s
""" % (md_table(["ArceOS 有", "赛题需要但 ArceOS 没有"], [
        ("地址空间抽象 `AddrSpace` + Sv39 页表", "每个进程一套独立页表，fork 时复制/共享"),
        ("任务 `TaskInner` + 抢占式调度 + `WaitQueue`", "进程 / 线程组 / PID / 父子关系 / 僵尸与 wait4"),
        ("VFS trait（`axfs_vfs`）+ `File` 抽象", "fd 表、`dup/pipe/socketpair/fcntl`、`/proc`、只读根上的写入"),
        ("`axhal` 定时器、中断、PLIC", "U-mode 陷入入口、`sret` 返回、`sstatus`/`satp` 切换"),
        ("smoltcp 协议栈", "BSD socket 语义（`socket/bind/listen/accept/connect/...`）"),
        ("无", "ELF 动态链接加载、`auxv`、glibc 所需的 TLS/`AT_RANDOM`"),
        ("无", "信号：`sigaction/sigreturn/sigaltstack/kill/tgkill/futex` 唤醒"),
    ]),
    md_table(["代码块", "Rust 行数"], rows))


def section_boot(ctx):
    arts = ctx["artifacts"]
    plat_rows = [(k, "`%s`" % v) for k, v in ctx["platconfig"]]
    art_rows = [
        ("`kernel-rv`", fmt_bytes(arts["kernel-rv"]), "RISC-V 内核 ELF（paddr 修补后）"),
        ("`sdcard-rv.img`", fmt_bytes(arts["sdcard-rv.img"]), "赛题 ext4 根文件系统（内核侧只读，写走 memfs 覆盖层）"),
        ("`kernel-la`", fmt_bytes(arts["kernel-la"]), "LoongArch 产物（当前不关注）"),
    ]
    return """
## 2. 构建流水线与启动参数

`make run-rv` 背后是三级嵌套的构建（`Makefile` → `compat/tools/build_runner.sh` →
ArceOS 自己的 `arceos/Makefile`），最后还有一次 **ELF 修补**：

%s

两个值得单独说明的点：

* **`patch_elf.py` 是必须的**。ArceOS 把内核链接在高半区（`0xffff_ffc0_8080_0000`），ELF 头里
  `p_paddr` 也写成了这个虚拟地址。QEMU 10 直接把 `p_paddr` 当物理地址加载，于是内核被"装到"
  48 位以外的地方，第一条指令就取不到。修补脚本把每个 `PT_LOAD` 的 `p_paddr` 改成
  `p_vaddr & 0xffff_ffff`（即 `0x8080_0000`），`p_vaddr` 保持不变——页表里仍是高半区映射。
* **`FEATURES` 是能力开关**。`alloc,fs,myfs,paging,irq,multitask` 决定 ArceOS 编进哪些模块；
  `myfs` 是关键的一项，它把"根文件系统由谁实现"的决定权交给应用（见 §10）。
* **`AXLOG_LEVEL=debug` 其实没生效**：`Makefile` 把它传给 `build-kernel`，但 `build-kernel` 和
  `build_runner.sh` 都不读它，真正生效的是 `build_runner.sh` 里的 `LOG="${LOG:-warn}"`。
  所以内核日志等级是 `warn`，`info!`/`debug!` 一律静默——`main.rs`/`test_runner.rs` 里那些
  `println!` 之所以可见，是因为它们绕过了 `axlog` 的等级过滤（`trace.rs` 的 `[TRACE]` 同理）。

平台参数（`platconfig/riscv64-qemu-virt.toml`，脚本直接读出来的）：

%s

%s

片上资源很窄：**单核**、1 GiB 物理内存。定时器每 10 ms 触发一次
（`TICK_INTERVAL_NANOS = 10_000_000`），经 SBI `set_timer` 重新装载，这就是整个系统的抢占节拍。
单核 + 关中断临界区，也直接决定了 §13 那个卡死问题的性质。
""" % (
        code_block("""make run-rv
 └─ make kernel-rv                       # Makefile
     ├─ make build-kernel arch=riscv64 output=kernel-rv AXLOG_LEVEL=debug
     │   └─ compat/tools/build_runner.sh riscv64 build
     │       └─ make -C arceos A=compat/oscomp-runner ARCH=riscv64 BUS=mmio \\
     │              LOG=warn OUT_CONFIG=.axconfig-riscv64.toml \\
     │              PLAT_CONFIG=platconfig/riscv64-qemu-virt.toml \\
     │              FEATURES=alloc,fs,myfs,paging,irq,multitask build
     │           └─ cargo build --target riscv64gc-unknown-none-elf
     │              → compat/oscomp-runner/oscomp-runner_*.elf
     └─ python3 patch_elf.py kernel-rv    # p_paddr := p_vaddr & 0xffff_ffff""", "text"),
        md_table(["配置项", "值"], plat_rows),
        md_table(["产物", "大小", "说明"], art_rows),
    )


def section_layout(ctx):
    return """
## 3. 两套页表与用户地址空间布局

每个用户进程有 **自己的一套 Sv39 页表**（`axmm::AddrSpace`），但它不是"空页表"：
创建时用 `copy_mappings_from(&kernel_aspace())` 把内核的高半区映射**整份复制**过来。于是
"进入内核"不需要换页表（内核映射在每个进程页表里都在），只需要换 `satp` 的根；
反过来，内核读写用户内存时也只是同一张页表里的低地址部分。

真正的约束是 **trampoline**：`sret` 之后 `satp` 已经指向用户页表，但下一条指令必须仍在
映射里。解决办法是把 `__alltraps` / `__restore` 所在的那一页（4 KiB，链接时按页对齐）同时映射到
**每个用户页表的 `TRAMPOLINE` 位置**（`config.rs`：`0x3F_FFFF_F000`，即 Sv39 用户空间的最高一页），
且**不带 U 位**——这段代码是在 S-mode 执行的，S-mode 不允许执行 U=1 的页（`trap/mod.rs` 里专门
写了这一点）。`TRAMPOLINE` 在 `AddrSpace` 的合法区间之外，所以用 `map_linear_override()` 绕过
范围检查。

用户地址空间的常量集中在 `process.rs` 的 `layout` 模块里（下图是从代码里照抄的常量，不是估算）：

%s

设计要点：

* **brk 堆与 mmap arena 靠一个"水位线"互不重叠**。`brk` 从 `heap_base`
  （`align_up_4k(主程序最高 PT_LOAD 的末尾)`，由 `elf_loader` 算出）向上长；`mmap(NULL)` 在
  `[0x1000_0000, user_mmap_top)` 里找空洞，但**起点取 `max(0x1000_0000, pcb.mmap_top)`**。
  `mmap_top` 就是水位线，初值等于 `heap_base`：`brk()` 越过它就把它抬上去（`syscall.rs:1580`），
  `mmap` 落下的区域也会抬高它（`:1703`）。这样两者都向高地址长、却永远不会互相踩；而
  `MAP_FIXED`/hint 只有在"整段真的空闲"时才被采纳（`can_access_range()` 不是"空闲"判断，
  必须再用 `find_free_area` 确认）。
  之所以要这么小心：`ld.so` 会在 `main()` 之前先 `mmap` 一批只读库，一旦和堆重叠，第一次写堆就
  页错误失败。
* **trap context 页在用户页表里有固定落点**（`layout::trap_context_base()` = `0x3FFF_E000`）。
  每个任务进入用户态时，`sscratch` 指向它；`__alltraps` 用它保存现场，内核侧则通过
  `TaskExtImpl` 里缓存的指针访问。这样做的好处是 `TrapContext` 只需要一份布局（`#[repr(C)]`，
  32 个通用寄存器 + `sstatus`/`sepc`/`kernel_satp`/`kernel_sp`/`trap_handler`/`kernel_tp`/`kernel_gp`，
  共 39 个 8 字节槽位 = 312 字节），汇编和 Rust 都不会写歪。
* **sigtrampoline 页**（`0x3FFF_D000`）是 `SIGRETURN` 的跳板：内核把返回地址设成它，用户态
  `ret` 过去就执行 `ecall SYS_rt_sigreturn`，把恢复现场的工作交回内核。
""" % code_block(aspace_diagram(), "text")


def section_task(ctx):
    return """
## 4. 任务、调度与"任务扩展"

内核侧的"执行单元"仍然是 ArceOS 的 `axtask::TaskInner`（TCB）。它管寄存器无关的那部分：
状态、栈、调度实体、唤醒条件。pid / 地址空间 / 信号这些 Linux 概念不在里面，于是用了
ArceOS 提供的**任务扩展**机制（`axtask::def_task_ext!`）：

```rust
// compat/oscomp-runner/src/main.rs
pub struct TaskExtImpl {
    pub pid: Pid,                 // 本线程的 TID（PCB 是 per-thread 的，pid == tid）
    pub tid: Pid,
    pub is_user: bool,            // 是否用户线程（内核线程没有 PCB）
    pub trap_ctx_vaddr: VirtAddr, // 本任务 trap-context 页在用户空间的地址
    pub trap_cx: TrapContext,     // 陷阱上下文的"工作副本"
}
def_task_ext!(TaskExtImpl);
```

```
                 axtask::TaskInner (TCB: 状态/栈/调度实体)
                        │  task_ext_ptr() 指向一段 per-task 扩展区
                        ▼
                 TaskExtImpl { pid, tid, is_user, trap_ctx_vaddr, trap_cx }
                        │  pid
                        ▼
   process::process_manager().get(pid) → Arc<Mutex<ProcessControlBlock>>
```

`trap_cx` 为什么要**按任务缓存**一份，而不是每次直接读写用户页里那份？因为系统调用可能阻塞
（`nanosleep`、`wait4`、`futex`、读磁盘），阻塞期间会切到别的任务；如果上下文只有一份、放在
用户页里，另一个进程的 trap 就会把它的现场覆盖掉。所以规则是：

1. `__alltraps` 把现场存到本任务的 trap-context 页；
2. `trap_handler` 第一次调 `current_trap_cx()` 时把它**读进** `TaskExtImpl.trap_cx`；
3. 整个处理过程中（包括阻塞、切走、回来）只动这份副本（`current_trap_cx_cached()` 是纯读，
   不碰锁）；
4. `trap_return()` 前再**写回**用户页（`write_current_trap_cx()`），然后 `__restore`。

注意 `current_trap_cx()` / `write_current_trap_cx()` 都不是"纯内存拷贝"：它们要
`current_pcb()` → `pcb.lock()` → `aspace.lock()` 才能读写用户页（`task.rs:204/239`）。也就是说
**每处理一个 trap 至少要多拿两次锁**，这正是 §13 那条锁链的源头之一。

调度相关的能力全部来自 `axtask`，本项目只是使用者：

| 能力 | API | 在本项目里的用途 |
|---|---|---|
| 建任务 | `TaskInner::new` / `spawn_task` | `fork`、`clone` 创建新的用户线程（共用同一个 `trap_return` 入口） |
| 抢占 | 10 ms 定时器 → `on_timer_tick()` | 时间片轮转；`nanosleep` 到期唤醒 |
| 主动让出 | `yield_now()` | `sched_yield`、`suspend_current_and_run_next` |
| 阻塞/唤醒 | `WaitQueue::wait_until` / `notify_one` | `wait4`、`futex`、pipe、`nanosleep` |
| 观察 | `set_task_switch_hook(..)` | 打印 `switch: pid44 -> pid45`，是排查卡死的主要线索 |

两个细节值得记住：

* **单核上的 `SpinNoIrq` 锁 == 关中断的锁**。内核在持锁期间本地中断是关的；反过来说，如果某段
  代码在**开中断**的情况下持锁，就可能被时钟中断打断，而中断处理路径再去拿同一把锁 → 自旋死锁。
  §13 的卡死与这个模式高度相关（不过目前还没有插桩确认究竟是自旋锁还是睡眠锁）。
* **内核线程没有 PCB**。`try_current_pid()` 返回 `None`，日志里就写成 `kernel task`。测试驱动
  （跑 `test_runner` 的那个线程）就是这种线程，它调 `fork/execve` 创建用户进程，然后 `wait4`。
"""


def section_process(ctx):
    return """
## 5. 进程抽象：在内核里补出来的一层

ArceOS 没有进程。本项目新增的核心数据结构是 **PCB（每线程一份）** + **线程组**
+ **全局进程管理器**，三者都在 `compat/oscomp-runner/src/process.rs`（约 1.6k 行）。

### 5.1 PCB 字段

字段名照抄代码，分组是我加的：

| 分组 | 字段 | 说明 |
|---|---|---|
| 身份 | `pid`, `tid`(扩展里), `tgid`, `ppid` | `pid==tid`；`tgid` 是线程组号，等于"进程号" |
| 生命周期 | `state`, `exit_code`, `exit_signal` | `Ready/Running/Blocked/Exited`；僵尸靠 `Exited + exit_code` 表示 |
| 地址空间 | `aspace`, `page_table_root` | 线程组共享同一个 `Arc<Mutex<AddrSpace>>` 和 satp 根 |
| 内存布局 | `heap_base`, `brk`, `mmap_top`, `user_stack_base/size` | `brk()` 与 `mmap(NULL)` 各自的游标 |
| 文件 | `fd_table`, `cwd`, `exe_path`, `argv` | `fd_table` 是 `Arc<Mutex<FdTable>>`：`fork` **复制表**、`clone(CLONE_FILES)` **共享表** |
| 关系 | `children`, `thread_group`, `wait_queue` | 子进程列表、线程组（含 `exit_group` 请求位）、`wait4` 等待队列 |
| 信号 | `signal_actions`, `signal_mask`, `pending_signals`, `sig_stack` | 处理函数表 / 阻塞掩码 / pending 位图 / `sigaltstack` |
| 其它 | `clear_child_tid`, `capture_output`, `output_buf` | futex 的 `CLONE_CHILD_CLEARTID` 目标；测试框架捕获 stdout |

### 5.2 生命周期

```
fork()   ── 复制 PCB（fd 表逐项 dup、信号表 Arc 共享、AddressSpace 走 COW）→ 子任务从 trap_return 返回 0
clone()  ── 按 flags 决定共享什么：CLONE_VM/THREAD → 同 tgid、同 aspace、新 trap_ctx 页
execve() ── 新建 AddrSpace（沿用同一 PCB 槽位）→ 加载 ELF/解释器 → 重建 stack/auxv
             → 重置 trap_cx（sepc=entry, sp=stack_top, sstatus 摆成 U-mode 形状）→ 不返回，直接 __restore
exit()   ── state=Exited，唤醒 wait_queue；子进程 reparent 给 PID 1
wait4()  ── 扫 children：有 Exited 的立即回收（释放 aspace/fd），否则 wait_queue 上睡
```

几个必须踩过才写得出的点：

* **PID 1 是真的 init**。`main()` 在任何 `alloc_pid()` 之前创建一个"内核驻留的 init"：它有 PCB、
  空地址空间、**不绑定任务**（永远不运行），唯一职责是当所有测试进程的父进程和孤儿收养者。
  否则一旦测试进程先 `fork` 再 `exit`，孤儿就成了没人 `wait` 的僵尸，父进程 `wait4` 会永久阻塞。
* **fd 表按进程复制，文件描述按 inode/pipe 共享**。`PCB.fd_table` 是 `Arc<Mutex<FdTable>>`：
  `fork()` 走 `FdTable::fork()` 逐项 `dup_handle()`，父子 fd 号独立；但表项里的 `offset`
  是共享的 `Arc<Mutex<u64>>`、pipe/socket 指向同一个 `MemPipe`，所以"父子各自 read 同一个
  描述符会推进同一个 offset"，这才是 Linux 的语义。只有 `clone(CLONE_FILES)` 才共享**同一个
  表**（线程）。`dup_handle()`/`release_handle()` 顺手加减 `MemPipe.readers/writers`，这就是
  `pipe` 的 EOF 判定为什么必须挂在 pipe 上、不能挂在 fd 上。
* **`execve` 才是 `O_CLOEXEC` 生效的时刻**：`close_on_exec()` 扫整张表，
  fd 表和 socket 表都要扫，否则 glibc 里的 `fopen`/`popen` 会泄漏描述符到子进程。
* **`clear_child_tid`**：`clone(CLONE_CHILD_CLEARTID)` 时记下用户地址，线程退出时内核写 0 并
  `futex_wake` —— 这是 glibc `pthread_join` 的实现基础，缺了它 `cyclictest`/`libctest` 的线程
  回收会一直等。
* **`exit_group` 与 `exit` 不同**：前者给线程组打 `request_exit`，组内每个线程在回到用户态前
  自行退出；后者只结束当前线程。
"""


def section_mm(ctx):
    patch_rows, without_marks = [], []
    for p in ctx["patches"]:
        if not p["path"].startswith("arceos/modules/"):
            continue
        if p["stage_lines"]:
            patch_rows.append(("`%s`" % p["path"], p["loc"], p["stage_lines"]))
        else:
            without_marks.append(p["path"])
    note = ""
    if without_marks:
        note = ("\n> 另外 `%s` 里也有中文注释，但只是测试代码的说明文字、没有 `阶段 N` 标记，"
                "不计入改动点。\n" % "`、`".join(without_marks))
    return """
## 6. 内存管理：`axmm` 是唯一被改动的内核模块

扫描整个 `arceos/` 目录，**既带中文注释、又带 `阶段 N` 标记（即相对上游被手工改过）的 Rust
文件只有 %d 个**，全在 `axmm` 里：

%s
%s
### 6.1 `AddrSpace` 增加了什么

`axmm::AddrSpace` 原本是"一段虚拟地址 + 一套页表 + 一个 backend（linear 或 alloc）"。为了跑
Linux 用户态程序，它长出了这些东西：

| API | 作用 | 为什么必须在内核里 |
|---|---|---|
| `map_alloc(start, size, flags, populate)` | 建立映射，`populate=false` 时**不分配物理页** | 惰性分配：`mmap`/`brk` 只登记 VMA，物理页在缺页时才有 |
| `map_linear_unchecked` / `map_linear_override` | 跳过范围检查的直接映射 | trampoline 位于 Sv39 最高页，超出 `AddrSpace` 的合法区间 |
| `copy_mappings_from(other)` | 把内核高半区映射复制进新页表 | 新建用户进程页表时"继承内核视野" |
| `find_free_area` | 在 `[base, end)` 里找空洞 | `mmap(NULL)` 的地址选择 |
| `unmap` / `protect` / `read` / `write` | 内核代读写用户内存 | `execve` 写 argv、`getdents` 写用户缓冲、`mprotect` |
| `handle_page_fault(vaddr, flags)` | 缺页处理入口 | 惰性分配 + CoW 都要在建页表的地方做 |
| `fork_cow_range(parent, start, end)` | 把父进程区间做成 CoW 副本 | 只有它知道哪些帧被两个页表映射 |
| `handle_cow_fault` / `break_cow` | 写时复制 | 同上 |

### 6.2 CoW：帧的引用计数必须和页表放在一起

`fork()` 不应该复制内存。但"共享一个物理帧"意味着**释放权不能归任何一方独有**：

```
share_frame(pa)  →  SHARED_FRAMES: BTreeMap<usize, usize> 里 +1（首次插入时置 1，再 +1 = 2）
put_frame(pa)    →  -1；返回 true 表示"还有人映射，别 free"，false 表示"可以 free"
```

`put_frame` 不直接被业务代码调用：它在 `backend/alloc.rs::dealloc_frame()` 里，也就是**所有**释放
用户帧的地方都会经过它。于是 `unmap` / 退出 / CoW 断开都自动带上了引用计数。
从没被共享过的帧根本不在表里，`put_frame` 直接返回 `false` —— **对非 `fork` 的路径零开销**，
这是这段代码最值得学的一个设计（不给常见路径加负担）。

`fork_cow_range()` 做的事（`aspace.rs:263`，逐 area 遍历而不是逐页遍历整个区间）：

1. 按父进程的 `MemoryArea` 给子进程建 area 描述符（`Backend::new_alloc(false)`）——父进程已经
   登记但还没摸过的惰性页因此在子进程里也只有"描述符 + 缺页时分配"；
2. 子页表 `remap(va, pa, flags - WRITE)`：指向同一批物理帧，但去掉 `W`；
3. `share_frame(pa)` 记一次共享；
4. 父页表 `protect(va, flags - WRITE)`，把父进程这一页也改成只读；
5. 在**两个** `AddrSpace` 的 `cow_pages` 集合里记下这个虚拟页（只记逻辑上可写的页）。

之后任何一方写这一页 → 页错误 → `trap_handler` 先问 `handle_cow_fault()`：命中 `cow_pages` 就
`break_cow()`——分配新帧、拷 4 KiB、`remap` 到新帧、`cow_pages.remove`、`dealloc_frame(旧帧)`
（内部走 `put_frame`，最后一个引用者才真正 free）、按 area 的 flags 恢复 `W` 位，然后重试那条指令。
`Drop for AddrSpace` 就是 `clear()`：先清 areas（释放各帧 → `put_frame`）再清 `cow_pages`。

另外 `protect()` 里对 CoW 页有特判：不能简单地把 flags 改回去（那等于让两个进程同时可写，
或者留下"页表只读但 `cow_pages` 仍记着"的矛盾状态），必须先 `break_cow_range()` 拿到私有副本；
若副本分配失败而新 flags 又要求可写，就直接返回 `NoMemory`，绝不让共享帧变可写。

### 6.3 惰性分配

`mmap(MAP_ANONYMOUS)` 和 `brk` 扩展都只调用 `map_alloc(..., populate=false)`：页表项建好，
但物理帧为空。第一次读/写触发缺页，`handle_page_fault()` 分配一页零帧并填进去。
只有当地址根本不在任何已登记区域里（或者区域不允许该访问）时才返回 `false`，调用方据此
投递 `SIGSEGV` —— 这就是"真信号"和"该补页"的分界线。

内核侧还有一个隐含要求：`AddrSpace::read/write` 必须能处理"目标页还没分配"的情况，
因为 `execve` 往用户栈写 argv 的时候，栈物理页往往还不存在。
""" % (len(patch_rows), md_table(["文件", "行数", "`阶段 N` 标记行数"], patch_rows), note)


def section_trap(ctx):
    return """
## 7. 特权级切换：trampoline、TrapContext 与 sstatus

这是整个项目最容易出错、也最值得写下来的一块。`trap.S` 里有四个符号：

| 符号 | 何时进入 | 关键动作 |
|---|---|---|
| `__alltraps` | 从 U-mode 陷入 | `csrrw sp, sscratch, sp` 换栈 → 存 32 个通用寄存器 → 存 `sstatus`/`sepc`/用户 `sp` → 载入内核 `tp`/`gp`、`kernel_satp`、`trap_handler`、`kernel_sp` → `csrw satp` + `sfence.vma` → `jr trap_handler` |
| `__restore` | 回 U-mode | `csrw satp, 用户根` → `csrw sscratch, a0`（TrapContext 地址）→ `mv sp, a0` → 清 SIE/置 SPIE 后 `csrw sstatus` → 恢复寄存器 → `ld sp, 2*8(sp)` → `sret` |
| `__alltraps_k` | **从 S-mode 陷入** | `addi sp, -34*8` 就地存现场（不换 satp、不碰 sscratch 里的用户栈）→ `mv a0, sp` → `csrr t2, sscratch` → `jalr t2` 跳 `trap_from_kernel` |
| `__restore_k` | 从陷阱返回内核代码 | 恢复寄存器 → `addi sp, 34*8` → `sret`（不需要切换页表） |

为什么需要 `_k` 这一套？因为 `stvec` 只有**一个**入口。`init()` 先 `set_kernel_trap_entry()`：
`stvec = __alltraps_k 在 trampoline 页里的偏移 + TRAMPOLINE`，**同时把 `trap_from_kernel` 的地址
写进 `sscratch`**。于是 `sscratch` 在两种模式下含义完全不同：

| 模式 | `stvec` | `sscratch` 含义 |
|---|---|---|
| 内核态（S-mode） | `__alltraps_k` | `trap_from_kernel` 的地址（`__alltraps_k` 用它 `jalr` 跳进 Rust） |
| 用户态（U-mode） | `TRAMPOLINE`（页首） | 本任务的 `TrapContext` 用户地址 |

`trap_handler()` 一进来就 `set_kernel_trap_entry()`，`trap_return()` 在返回用户态前再
`set_user_trap_entry()`（`stvec = TRAMPOLINE`）。这样"内核代码被中断"和"用户代码被中断"走不同
入口，前者绝不能去读 `sscratch` 当作用户栈指针。

两个由此带来的硬性要求：

* **`__alltraps` 必须位于 4 KiB 页的开头**（`trap.S` 里是 `.align 12`）。因为 `stvec` 被设成
  `TRAMPOLINE` 这个**页首地址**，而整页代码是按"物理页"映射过去的；如果入口只在页内 0xde8，
  CPU 会从页首开始执行无关字节。
* **trampoline 的物理地址是算出来的**：`pa = (__alltraps & !0xfff) - 0xFFFF_FFC0_0000_0000`
  （直接映射区的偏移）。内核页表和每个用户页表都在 `TRAMPOLINE` 处映射这**同一个物理页**，
  不带 `U` 位（S-mode 不允许执行 `U=1` 的页）。

### 7.1 TrapContext 布局

`#[repr(C)]`，39 个 8 字节槽，共 312 字节（汇编里的偏移必须与它逐字段对应）：

| 偏移 | 内容 |
|---|---|
| `0x000` | `x[0..32]`：`x0..x31`（`x2`=sp，`x17`=a7，`x10..x15`=a0..a5） |
| `0x100` | `sstatus` |
| `0x108` | `sepc`（syscall 时由 `cx.sepc += 4` 跳过 `ecall`） |
| `0x110` | `kernel_satp`（已带 Sv39 模式位：`(8 << 60) \\| (root >> 12)`） |
| `0x118` | `kernel_sp`（每次返回前现取当前内核栈指针写入） |
| `0x120` | `trap_handler`（`__alltraps` 直接 `jr` 过去） |
| `0x128` | `kernel_tp` |
| `0x130` | `kernel_gp` |

后两个字段（`kernel_tp` / `kernel_gp`）是踩坑之后加的：

* **tp**：RISC-V 用户态把 `tp` 当 TLS 指针用，glibc 会随便改它。如果进入内核后不恢复内核自己的
  `tp`，ArceOS 的 per-CPU 数据（`axhal::percpu`）就全读错。
* **gp**：ArceOS 用 `gp` 做 per-CPU 基址 / 全局指针，用户程序同样有自己的 `gp`。

所以 `trap_return()` 里先 `mv` 把当前 `sp/tp/gp` 写进 trap context，再由 `__alltraps` 在保存用户
寄存器之后把内核的 `tp/gp` 载回来。

### 7.2 `sstatus` 三条定律（`app_init_context`）

构造"准备 `sret` 到用户态"的 `sstatus` 时，必须满足：

| 位 | 值 | 原因 |
|---|---|---|
| `SPP` | User | `sret` 后回 U-mode |
| `SPIE` | 1 | `sret` 用 SPIE 恢复 U-mode 的中断使能；为 0 的话用户态再也不会有时钟中断 |
| `SIE` | 0 | **`__restore` 在 `sret` 前会 `csrw sstatus`；若此刻 SIE=1，trampoline 后面几条指令就可能被定时器打断** |

第三条不是理论洁癖，是实际修过的 bug：一旦定时器在 `__restore` 中途进来，`__alltraps` 会把
trampoline 自己的寄存器现场当成"用户现场"存下去，`sscratch` 里也已经不是用户栈指针了。表现是
用户程序随机崩在莫名其妙的地址（当时是 `basic/brk`、`basic/unlink` 随机崩在 `ld.so` 里）。
现在有两道保险：

1. `__restore` 在写 `sstatus` 之前**强制** `sstatus &= ~SIE`、`sstatus |= SPIE`（`trap.S:78-80`）；
2. `app_init_context()` 构造时临时 `clear_sie()` 取快照，再按内核原来的 SIE 恢复回去，
   保证构造过程不改动内核自身的中断状态（`context.rs`）。

顺便记一个容易漏的点：`kernel_satp` 传进来的是**物理根地址**，写进 `TrapContext` 前必须转成
`(8 << 60) | (root >> 12)`；少了这一步，第一次 trap 会切到 Bare 模式然后跳到未映射地址。

### 7.3 trap 分发

`trap_handler()` 先 `trace_log!` 记录 `(pid, scause, stval, sepc)`（阶段 0 的观测设施），然后：

| 来源 | 处理 |
|---|---|
| `EXC_USER_ECALL` | `sepc += 4`；**`enable_supervisor_interrupt()`**；读 `a7` 分发 syscall；返回值写 `a0` |
| `EXC_STORE_PAGE_FAULT` / `EXC_STORE_FAULT` | 先 `handle_cow_write_fault`（CoW 就复制一份），再 `handle_user_page_fault`（惰性分配），都失败才 `SIGSEGV` |
| `EXC_LOAD_PAGE_FAULT` / `EXC_INST_PAGE_FAULT` | `handle_user_page_fault`，失败 `SIGSEGV` |
| `EXC_ILLEGAL_INSTRUCTION` / `EXC_BREAKPOINT` | `SIGILL` / `SIGTRAP` |
| `IRQ_S_TIMER` | `set_next_trigger()` + `axtask::on_timer_tick()`，然后调度 |
| `IRQ_S_EXTERNAL` | 交给 `axhal::irq::handle_irq()`（virtio-blk / virtio-net / UART） |

**`:194` 的 `enable_supervisor_interrupt()` 是全部麻烦的源头**：它让整个 syscall 体在开中断的
状态下执行——这是必须的（`nanosleep`、`wait4`、阻塞读都要能被打断、被抢占），但也意味着
"syscall 期间任何一刻都可能发生任务切换"。§13 的卡死就发生在这个前提和"关中断的自旋锁"之间。
"""


def section_syscall(ctx):
    rows = []
    for cat, names in ctx["dispatch_groups"]:
        rows.append(("`%s`" % cat, len(names), ", ".join("`%s`" % n[4:] for n in names)))
    return """
## 8. 系统调用层（`syscall.rs`，%d 行）

结构非常直白：一张 `pub const SYS_xxx: usize = N;` 常量表（%d 个）+ 一个 `match sys_num` 的巨型
分发（%d 个分支）+ 每个 syscall 一个 `fn sys_xxx(...) -> AxResult<isize>`。没实现的一律
`axlog::warn!` 后返回 `AxError::Unsupported`（用户态看到 `-ENOSYS`），这就是"缺功能但不崩"的兜底。

%s

### 8.1 返回值与 errno：一个必须转换的坑

`trap_handler` 里 `Ok(v) => v as isize`，`Err(e) => -(LinuxError::from(e).code())`。
**不能直接返回 `AxError::code()`**：那是 ArceOS 内部的 `AxErrorKind` 判别值（1..=25），不是
Linux errno。例如 `NoSuchProcess` 会变成 25（Linux 的 `ENOTTY`），`PermissionDenied` 变成 5
（`EIO`）。用户态 glibc 把返回值取负当 errno 用，所以必须过一层 `LinuxError::from()` 映射。

### 8.2 几个"看起来简单，其实有语义"的实现

| syscall | 要点 |
|---|---|
| `clone` | 按 `flags` 决定共享粒度：`CLONE_VM` 共享地址空间、`CLONE_THREAD` 同 `tgid` 且登记进线程组、`CLONE_SETTLS` 写子任务 `tp`、`CLONE_CHILD_SETTID/CLEARTID` 记录用户地址、`CLONE_PARENT_SETTID` 由父写 tid。线程要**新分配一个 trap-context 页**（`tc_addr`），因为 `trap_cx` 是每任务一份 |
| `execve` | 不改 PCB 槽位，但**换掉 `aspace`**：新建 `AddrSpace` → 加载主程序 → 若有 `PT_INTERP` 再加载 `ld.so` → 重建用户栈（argc/argv/envp/auxv）→ 重置 `trap_cx`（`sepc=entry`，`sp=stack_top`）→ 直接 `trap_return()`，不回到用户态原位置 |
| `rt_sigreturn` | 特殊：`do_sigreturn_syscall()` 把恢复好的上下文**直接写进用户页**，所以 `trap_handler` 必须重新 `current_trap_cx()` 读一次，不能沿用旧副本 |
| `wait4` | 先扫 `children`，有 `Exited` 的立即回收（释放地址空间/fd 表），没有就在 `wait_queue` 上睡；`WNOHANG` 直接返回 0 |
| `exit_group` | 给线程组打 `request_exit`，组内线程在下次回用户态前各自退出；`exit` 只结束当前线程 |
| `futex` | 只做 `WAIT/WAKE` 两类（glibc 只用这两类做锁和 `pthread_join`）；`CLONE_CHILD_CLEARTID` 退出时写 0 + wake |
| `mmap/mprotect/munmap` | 走 `AddrSpace` 的 `map_alloc/protect/unmap`；`MAP_FIXED` 要先 `unmap` 再映射；`MAP_ANONYMOUS` 不给物理页（惰性） |
| `brk` | 只改 PCB 的 `brk` 游标并按需 `map_alloc(populate=false)`，不立刻分配内存 |
| 故意 no-op | `madvise/msync/mlock/munlock/set_robust_list/sched_setaffinity/sync/rseq` 返回 0：语义上可以忽略，返回错误反而会让程序走异常分支 |

> 单核环境下 `sched_setaffinity` 返回 0、`sched_getaffinity` 返回一个只有 CPU0 的掩码，
> 是"诚实"的做法：程序据此认为自己是单核，不会去起 N 个工作线程做自旋等待。
""" % (loc(ctx["paths"]["syscall"]), len(ctx["syscalls"]),
       ctx["dispatch_count"], md_table(["分类", "数量", "syscall"], rows))


def layout_diagram(rows, label_w=14):
    """画一个"左列标注 / 中间格 / 右侧备注"的方框。

    `rows` 的元素有两种：
      ("cell", label, text, note)  —— 一格内容
      ("sep", label[, note])       —— 一条横线；第一个 sep 是顶边，最后一个是底边
    """
    cells = [r for r in rows if r[0] == "cell"]
    w = max([display_width(r[2]) for r in cells] or [0])
    bar = "\u2500" * (w + 2)
    seps = [i for i, r in enumerate(rows) if r[0] == "sep"]
    out = []
    for i, r in enumerate(rows):
        if r[0] == "sep":
            note = r[2] if len(r) > 2 and r[2] else ""
            if i == seps[0]:
                left, right = "\u250c", "\u2510"
            elif i == seps[-1]:
                left, right = "\u2514", "\u2518"
            else:
                left, right = "\u251c", "\u2524"
            line = (r[1] or "").ljust(label_w) + left + bar + right
            if note:
                line += "  \u2190 " + note
            out.append(line)
            continue
        _, label, text, note = r
        line = "%s\u2502 %s%s \u2502" % (
            (label or "").ljust(label_w), text, " " * (w - display_width(text)))
        if note:
            line += "  \u2190 " + note
        out.append(line)

    def box_width(line):
        return display_width(line.split("  \u2190 ")[0])

    widths = {box_width(l) for l in out}
    assert len(widths) == 1, "layout_diagram(): 行宽不一致 %s" % widths
    return "\n".join(out)


def stack_diagram():
    """`execve` 之后的用户栈布局：三列 = 地址标注 / 栈内容 / 备注。"""
    rows = [
        ("sep", "stack_top \u2500\u2500\u25ba"),
        ("cell", "", "strings: argv/envp/execfn", ""),
        ("sep", ""),
        ("cell", "", "AT_NULL      (0, 0)", ""),
        ("cell", "", "AT_EXECFN    (31, ptr)", ""),
        ("cell", "", "AT_RANDOM    (25, ptr)", "16 字节随机数，glibc 的 stack canary 用"),
        ("cell", "", "AT_SECURE    (23, 0)", ""),
        ("cell", "", "AT_CLKTCK    (17, 100)", ""),
        ("cell", "", "AT_HWCAP     (16, 0)", ""),
        ("cell", "", "AT_PLATFORM  (15, ptr)", '"riscv64"'),
        ("cell", "", "AT_EGID/GID/EUID/UID (14/13/12/11, 0)", ""),
        ("cell", "", "AT_ENTRY     (9, main_entry)", ""),
        ("cell", "", "AT_FLAGS     (8, 0)", ""),
        ("cell", "", "AT_BASE      (7, interp_bias)", "ld.so 的加载基址，静态程序为 0"),
        ("cell", "", "AT_PAGESZ    (6, 4096)", ""),
        ("cell", "", "AT_PHNUM/PHENT/PHDR (5/4/3)", ""),
        ("sep", ""),
        ("cell", "", "envp[] 以 NULL 结尾", ""),
        ("cell", "", "argv[] 以 NULL 结尾", ""),
        ("cell", "", "argc", "sp 指向这里"),
        ("sep", "stack_top - N"),
    ]
    return layout_diagram(rows)


def aspace_diagram():
    """用户地址空间从低到高的区间划分（`process.rs::layout` 的真实值）。"""
    rows = [
        ("sep", "0x0000_0000"),
        ("cell", "", "空页（NULL 保护，未映射）", ""),
        ("sep", "0x0001_0000"),
        ("cell", "", "主程序 PT_LOAD（代码/数据/只读库）",
         "PIE bias = 0x1_0000；非 PIE 程序 bias = 0"),
        ("sep", "  heap_base"),
        ("cell", "", "brk 堆（向上长）", "起点 = align_up_4k(主程序最高 PT_LOAD 末尾)"),
        ("sep", "0x1000_0000"),
        ("cell", "", "mmap(NULL) arena",
         "下界 = user_mmap_base()；起点 = max(0x1000_0000, mmap_top)"),
        ("sep", "   mmap_top"),
        ("cell", "", "空洞（brk / mmap 都还没用到）", ""),
        ("sep", "0x3E00_0000"),
        ("cell", "", "user stack（1 MiB，向低地址长）",
         "user_mmap_top() = user_stack_top() - 1 MiB"),
        ("sep", "0x3F00_0000", "user_stack_top()"),
    ]
    extra = [
        "0x3FFF_D000     sigtrampoline 页（4 KiB，`ecall SYS_rt_sigreturn` 跳板）",
        "0x3FFF_E000     trap context 页（4 KiB，每线程一页，`sscratch` 指向它）",
        "0x3F_FFFF_F000  TRAMPOLINE 页（`__alltraps`/`__restore`，无 U 位，S-mode 执行）",
        "0x4000_0000     ld.so 的 bias（动态链接程序的 interpreter 映射在 1 GiB 处）",
        "0x40_0000_0000  用户地址空间上界（Sv39 用户半区 2^38）",
        "0xFFFF_FFC0_0000_0000  直接映射区起点（phys-virt-offset）",
        "0xFFFF_FFC0_8080_0000  内核镜像（kernel-base-vaddr，每个用户页表都复制了一份）",
    ]
    return layout_diagram(rows) + "\n\n" + "\n".join(extra)


def section_elf(ctx):
    return """
## 9. ELF 加载与 glibc 兼容（`elf_loader.rs`）

赛题镜像是 **glibc 动态链接**程序，所以加载器不能只认 `PT_LOAD`。实现（`load_elf_image`）：

1. 解析 `Elf64_Ehdr`，看 `e_type`：`ET_DYN`（PIE / DSO）需要 `bias`，`ET_EXEC` 用 0；
2. 遍历 `Elf64_Phdr`：
   * `PT_INTERP` → 取出解释器路径字符串（如 `/lib/ld-linux-riscv64-lp64d.so.1`）；
   * `PT_LOAD` → `align_down_4k(vaddr) .. align_up_4k(vaddr+memsz)` 交给
     `aspace.map_alloc(..., populate=true)`，写 `filesz` 字节文件内容，`memsz-filesz` 部分补零（BSS）；
   * 顺便记下 **program headers 落在哪个 LOAD 段里**，算出 `AT_PHDR` 的用户地址；
3. 返回 `LoadedImage { entry, heap_base, phdr, phent, phnum, bias, is_dyn, interp }`。

地址偏置是硬编码的约定（`syscall.rs`）：

| 对象 | 条件 | bias |
|---|---|---|
| 主程序 | `ET_DYN` | `0x1_0000` |
| 主程序 | `ET_EXEC` | 0 |
| 解释器 | `ET_DYN` | `0x4000_0000` |
| 解释器 | `ET_EXEC` | 0 |

解释器的查找也做了两手准备（`find_loader`）：先查内存覆盖层 `memfs`（`/lib/...` 路径）,
再用 basename 去根文件系统里找——赛题镜像里 glibc / musl 的目录布局并不统一。

### 9.1 用户栈与 auxv

`execve` 之后的栈是这样摆的（从高地址往低）：

%s

`AT_RANDOM` 那 16 字节不是可选项：glibc 启动时用它初始化 TLS 里的 canary，缺了它（或指向不可读
内存）会在 `__libc_start_main` 里立刻挂掉。`AT_PHDR` 必须指向**已经映射的用户地址**，所以
`load_elf_image` 里专门算了"`e_phoff` 落在哪个 LOAD 段的什么偏移"。

栈本身是 `map_alloc(..., populate=true)` 一次性映射 1 MiB（`layout::USER_STACK_SIZE`），而不是
惰性——因为 `execve` 马上要往里写 argv，惰性映射会让内核写用户栈时缺页，而那个上下文里没有
"用户态 trap"可以重试。注意 `config.rs` 里还有一个同名但**没人用**的 `USER_STACK_SIZE = 8 MiB`，
真正生效的是 `process::layout` 里那个 1 MiB 常量（`RLIMIT_STACK` 也报这个值）。
""" % code_block(stack_diagram())


def section_fs(ctx):
    return """
## 10. 文件系统：只读 ext4 + 内存覆盖层

赛题镜像 `sdcard-rv.img` 是 **ext4**，挂在 virtio-blk 上。QEMU 命令行里它是**读写**挂载的
（`-drive file=sdcard-rv.img,if=none,format=raw,id=x0`，没有 `readonly=on`），但内核侧的 ext4
实现只读——`ext4_view` 本身没有写路径，所以内核从不回写镜像。而测试程序会 `mkdir /tmp/x`、
重定向输出、写临时文件，于是所有"写"都落到内存覆盖层。文件系统分成四层：

```
syscall (openat/read/write/getdents64/...)
        │
        ▼
fd 表（PCB.fd_table：FdKind = File/Dir/Stdin/Stdout/StdErr/Null/Pipe/Socket）
        │
        ▼
VFS 命名空间（axfs::root::RootDirectory：挂载点 /、/dev、/tmp、/proc ...）
        │
        ├── memfs（RAM 覆盖层）：所有"写"都落在这里，读优先命中这里
        └── Ext4FileSystem（ext4_vfs.rs，实现 axfs_vfs::VfsOps/VfsNodeOps）
                └── ext4_view（纯 Rust ext4 只读解析器）
                        └── DiskReader（myfs.rs）：AxDisk::read_at + 32 KiB 预读缓存
```

### 10.1 根文件系统是怎么接进去的

ArceOS 的 `axfs` 有一个 `myfs` feature：如果打开了它，`init_filesystems()` 不再自己选文件系统，
而是调用应用实现的 `MyFileSystemIf::new_myfs(disk)`（`crate_interface`，编译期分发，无动态开销）。
本项目在 `myfs.rs` 里实现它：

```rust
#[crate_interface::impl_interface]
impl MyFileSystemIf for CompatFs {
    fn new_myfs(disk: AxDisk) -> Arc<dyn VfsOps> {
        // ext4_view 只读解析；失败就退回 ramfs（至少还能启动）
        match ext4_view::Ext4::load(Box::new(DiskReader::new(disk))) {
            Ok(ext4) => Arc::new(Ext4FileSystem::new(ext4)),
            Err(_)   => Arc::new(axfs_ramfs::RamFileSystem::new()),
        }
    }
}
```

`DiskReader` 里有一个很实际的小优化：`ext4_view` 是按块（4 KiB）要数据的，一个 1.7 MB 的
busybox 会产生几百次 virtio 请求；这里每次 `read` 都至少读 **32 KiB** 进缓存，后续命中就走内存
拷贝。日志里的 `[disk] miss #N` 就是它的计数器（前 40 次打印，方便看 I/O 模式）。

### 10.2 `ext4_vfs.rs`：把 ext4_view 包成 `VfsOps`

`ext4_view::Ext4` 内部用 `Rc`，不是 `Send + Sync`，不能塞进 `VfsNodeRef`。所以用一个
`static AtomicPtr` 存全局实例，`VfsNodeOps`（`lookup/create/read_at/write_at/getattr/readdir`）
按 inode 号间接访问它；另外还会**合成只存在于挂载点的目录**（`/dev`、`/tmp`、`/proc`）——
`axfs` 的 `mount` 会先对主文件系统 `create(path, Dir)` 再 `lookup(path)`，而只读 ext4 里
这些目录可能根本不存在，不合成就会挂载失败。

### 10.3 memfs：只读根上的"写"

`memfs.rs` 是一组以路径为键的 `BTreeMap`（`files: Vec<u8>`、`symlinks`、硬链接 `links`、
`modes`、`owners`），共同充当 RAM 覆盖层：

| 操作 | 行为 |
|---|---|
| `read` / `readdir` | 先查覆盖层，未命中回落到 ext4 |
| `create` / `write` / `truncate` / `unlink` / `mkdir` / `rename` | 只改覆盖层，ext4 保持不变 |
| `stat` | 覆盖层优先；否则用 ext4 的 inode 信息（`ino` 保持稳定） |

这样既满足了"测试能写文件"，又保证镜像内容自始至终不被修改（QEMU 挂的是可写盘，但内核里
根本没有写 ext4 的代码路径），每次运行的初始环境都干净。

### 10.4 `/proc`

`procfs.rs` 不是真的 procfs，而是**按需合成**：`lookup()` 认识 `/proc`、`/proc/self`、
`/proc/thread-self`、`/proc/<tgid>` 这些目录，以及 `/proc/self/{exe,cmdline,comm,stat,status}`
和 `/proc/meminfo`；`/proc/self/exe` 在 `sys_readlinkat` 里特殊处理。内容直接从 PCB 里取
（`argv`、程序名、pid/ppid 等），`meminfo` 从分配器统计里取。

为什么值得做？因为很多程序（busybox 的 `ps`、glibc 的某些初始化、测试框架自己）会读 `/proc`，
读到 `ENOENT` 只是"降级"，但读到**半个文件**或**格式不对的 stat** 就会解析失败甚至崩。
"""


def section_devices(ctx):
    return """
## 11. 设备与网络

### 11.1 设备发现与中断

`axdriver` 用 `dyn` feature 做运行时设备枚举（MMIO 探测），本项目启用 `block`；
virtio-blk 的 MMIO 窗口在 `0x1000_1000` 起的 8 个 4 KiB 槽位（`platconfig` 里的
`virtio-mmio-ranges`）。中断路径是标准的：

```
PLIC → stvec(__alltraps) → trap_handler → IRQ_S_EXTERNAL
     → axhal::irq::handle_irq() → 对应驱动的 IrqHandler
     → virtio-blk：唤醒等待该请求的块设备队列
     → virtio-net：把收到的包交给 smoltcp
```

`board/qemu.rs` 里那个 `irq_handler()` 只是"兜底打印"，真正的中断分发在 `axhal`。

### 11.2 网络：BSD socket 外壳 + smoltcp 内核

`net.rs`（556 行）把 `axstd::net`（`TcpListener` / `TcpStream` / `UdpSocket`，底层是
`axnet` + smoltcp）包装成 Linux socket：

| 层 | 做的事 |
|---|---|
| `sys_socket/bind/listen/accept/connect/send/recv/...` | 参数校验、`sockaddr` 与用户内存互拷、fd 分配/替换 |
| `Socket` 枚举 | `TcpListener(Mutex<..>)` / `TcpStream(Mutex<..>)` / `Udp(Mutex<..>)` |
| fd 表 | socket 也是 `FdKind` 的一种，`dup/close/fcntl` 与普通文件一致 |
| `socketpair` | 不走网络栈：两个 `MemPipe` 互相接上，语义等价于 `AF_UNIX` 流式套接字 |

有两个细节能看出"是被赛题逼出来的"：

* `sys_connect` 遇到还没转换的 listener，会**原地把 fd 里的 listener 换成 stream**
  （`FdTable::replace_socket`），并保留原 fd 号与 `CLOEXEC` 标志。有些程序的写法是
  `socket(); bind(); listen(); connect();`，Linux 上这是错的，但赛题里出现了。
* `SOCK_CLOEXEC` / `SOCK_NONBLOCK` 从 `socket()` 的参数里解析后存进 fd 表项，`execve` 时统一清理
  （`close_on_exec()`），否则监听 socket 会漏进下一个镜像。

阻塞（`accept`/`connect`/`recv` 无数据）发生在 `axstd::net` 内部：轮询 `poll_interfaces()` +
让出 CPU，而不是在这里自旋。到 `netperf`/`iperf` 这类压测时，这个设计的吞吐和延迟都还未经
验证——目前它们排在 `cyclictest` 之后，还没跑到。
"""


SNAPSHOT = {
    "snapshot": True,
    "log": "内置快照（`make run-rv`，420 s 后被 timeout 终止；两次运行结果完全一致）",
    "passed": [("busybox-glibc", 0), ("basic-glibc", 0)],
    "skipped": [
        "lua-glibc（镜像里没有 lua，NotFound）",
        "libctest-glibc（×3 个用例，NotFound / NotADirectory）",
        "iozone-glibc（NotFound）",
        "iperf-glibc（NotFound）",
        "libcbench-glibc（NotFound）",
        "unixbench-glibc（test_runner.rs 里硬编码跳过）",
        "lmbench-glibc（test_runner.rs 里硬编码跳过）",
    ],
    "failed": [],
    "hang_thread": ("45", "0x0"),
    "killed_by_timeout": True,
    "suites_started": ["busybox", "basic", "lua", "libctest", "iozone", "unixbench",
                       "iperf", "libcbench", "lmbench", "cyclictest"],
}


def section_results(ctx):
    r = ctx["results"] or SNAPSHOT
    snapshot = bool(r.get("snapshot")) or ctx["results"] is None
    if isinstance(r["passed"], dict):
        passed_rows = [("`%s`" % k, "0" if v == 0 else str(v))
                       for k, v in sorted(r["passed"].items())]
    else:
        passed_rows = [("`%s`" % k, str(v)) for k, v in r["passed"]]
    skipped_rows = [(s,) for s in r["skipped"]] or [("（无）",)]
    failed_rows = [(s,) for s in r.get("failed", [])]
    passed_rows = passed_rows or [("（无）", "—")]
    began = ", ".join("`%s`" % s for s in r.get("suites_started", [])) or "—"
    if r.get("suites_finished"):
        unfinished = [s for s in r["suites_started"] if s not in r["suites_finished"]]
    else:
        unfinished = []
    last = r.get("last_trace")

    parts = ["", "## 12. 实测结果", "", "数据来源：%s" % r["log"], ""]
    parts += ["### 12.1 通过的", "", md_table(["套件", "退出码"], passed_rows), ""]
    if snapshot:
        parts += [
            "`basic-glibc` 是 %d/%d 全过（`test_runner.rs` 里 `BASIC_TESTS` 一共 %d 项），"
            "包含 fork/execve/wait4/pipe/共享内存/信号等基础语义；" % (
                len(ctx["basics"]), len(ctx["basics"]), len(ctx["basics"])),
            "`busybox-glibc` 通过意味着 shell 能起来、`ls/cat/echo/mkdir` 这类工具链可用"
            "——这两项过了，说明“进程 + 文件 + 页表 + trap”这条主链路是通的。",
            "",
        ]
    if failed_rows:
        parts += ["失败的用例：", "", md_table(["用例"], failed_rows), ""]

    parts += ["### 12.2 跳过的", "", md_table(["被跳过的套件"], skipped_rows), ""]
    if snapshot:
        parts += [
            "**这些 SKIP 不是内核 bug**：`lua`、`libctest`、`iozone`、`iperf`、`libcbench` 的",
            "`SKIP` 原因是打开镜像里的路径时 `NotFound`/`NotADirectory` ——文件根本不在 "
            "`sdcard-rv.img` 里",
            "（镜像版本和 `testsuits-for-oskernel` 的预期布局不一致）。`unixbench`/`lmbench` 则是",
            "`test_runner.rs` 里硬编码跳过的。",
            "",
        ]

    parts += ["### 12.3 卡住的", "", "启动过的套件：%s" % began, ""]
    if snapshot:
        parts += [
            "`cyclictest-glibc` **挂死**。最后一条业务日志（`axlog::warn!` 的输出，pid45）：",
            "",
            code_block("[dbg] thread 45 entered: sepc=0 sp=0 ra=0 tp=0 sstatus=Sstatus{bits:0}"),
            "它出现在 `switch: pid44 -> pid45` 之后（pid44 刚做完 `nr=115 clock_nanosleep`）。",
            "之后 420 秒内**没有任何 `[TRACE] trap` 输出**——这一点很关键：如果 CPU 在用户态空转，",
            "10 ms 一次的时钟中断必然会打印 trap 行；一行都没有，说明 CPU 停在**内核态**。",
            "宿主侧采样也印证了：vCPU 线程 `state=R`，`utime` 在 3 秒内涨 202 tick（≈100% CPU），",
            "**不是 `wfi` 空转，也不是 panic 停机**。",
            "",
            "本次运行在超时（420 s）后被终止，线程 `45`（`sepc=0x0`）之后再无输出。",
            "",
            "> `sepc=0 sp=0 ra=0` 不是线索：这是新任务 `TaskExtImpl.trap_cx` 的零值初态",
            "> （`TrapContext::zeroed()`），`clone` 路径下它本来就是全零，之后才由 "
            "`trap_return()` 填。",
            "",
        ]
    else:
        if last:
            where = ("最后一条 `[TRACE]` 日志（全文共 %d 条）是：\n\n%s" % (
                r.get("trace_lines", 0), code_block("[TRACE] " + last)))
        else:
            where = "这份日志里没有任何 `[TRACE]` 行（跟踪日志可能被 `set_verbose(false)` 关掉了）。"
        if unfinished:
            where += "\n没有看到结束标记的套件（即卡在这些套件里）：%s。\n" % ", ".join(
                "`%s`" % s for s in unfinished)
        if r.get("trace_lines", 0) == 0:
            where += ("\n整份日志里同样没有 `[TRACE]` 行：时钟中断每 10 ms 一次，真在用户态空转"
                      "必然会留下 trap 记录，所以更像是 CPU 停在内核态（判读方法见 §13）。\n")
        elif last:
            where += ("\n最后一条 `[TRACE]` 之后再没有新的 trap，说明进程此后再没回到用户态"
                      "（判读方法见 §13）。\n")
        if r.get("hang_thread"):
            who = "卡住的是线程 `%s`（`sepc=%s`）。" % r["hang_thread"]
        else:
            who = "没有发现 `thread N entered:` 形式的挂死线索。"
        parts += [
            where,
            who,
            "是否超时：" + ("是（日志里有 `terminating on signal 15`）" if r.get("killed_by_timeout")
                            else "否（日志里没有 timeout 终止的痕迹）"),
            "",
        ]
    return "\n".join(parts)


def section_hang(ctx):
    return """
## 13. 卡死分析：`cyclictest` 停在哪里

### 13.1 先把位置夹住

那条 `[dbg] thread 45 entered` 是**新任务闭包里的第一件事**，位置在 `syscall.rs:795`：

```rust
let mut task = axtask::TaskInner::new(move || {
    { let cx = crate::task::current_trap_cx_cached();   // 只读缓存，不碰锁
      axlog::warn!("[dbg] thread {} entered: ...", pid_for_task, ...); }
    crate::trap::trap_return();                          // ← 之后就没有任何输出
}, ...);
```

所以卡死范围被夹在 **`trap_return()` 内部**（`trap/mod.rs:354`），它依次做：

| 步骤 | 代码 | 拿的锁 |
|---|---|---|
| 1 | `disable_supervisor_interrupt()` | —（从此 SIE=0） |
| 2 | `set_user_trap_entry()` | — |
| 3 | 读当前 `sp/tp/gp`，`current_trap_cx()` 写回这三个字段 | `process_manager` → `pcb` → `aspace` |
| 4 | `write_current_trap_cx()` | `process_manager` → `pcb` → `aspace` |
| 5 | `current_trap_cx_user_va()` | —（纯读任务扩展） |
| 6 | `current_user_token()` | `process_manager` → `pcb` → `page_table_root` |
| 7 | `jr __restore` | — |

锁链在 `task.rs` 里看得很清楚：`current_pcb()` 第一句就是
`process::process_manager().lock().get(pid)`，然后 `pcb.lock()`、`guard.aspace.lock()`。
而 `axstd::sync::Mutex` 在启用 `multitask` 时**不是自旋锁，是睡眠锁**（基于 `WaitQueue`）——
它的 `lock()` 拿不到时会 `wq.wait_until(..)`，把自己挂起并切换到下一个任务。

于是有一个很容易被忽略的坏组合：

> **在"全程 SIE=0"的 `trap_return()` 里去拿一个可能睡眠的锁。**

一旦真的睡下去，时钟中断已经被关掉了，**没有任何事件能把它唤醒**；等待队列里的任务越积越多，
最后要么停在 idle 的 `wfi`（CPU 0 %），要么在 run queue 上反复切换（CPU 100 %）。实测是后者。

### 13.2 谁有可能正持着这些锁？

`process_manager` / `pcb` / `aspace` 都是睡眠锁，持锁区间里可能睡眠——这本身就危险：

* syscall 体在 `trap/mod.rs:194` 显式 `enable_supervisor_interrupt()`，于是**整个 syscall 都在
  可抢占状态下执行**；
* 一个任务在 syscall 里拿着 `pcb`/`aspace`（例如 `mmap` 走 `AddrSpace`）时被时钟中断打断，
  调度器切走；
* 下一个任务（这里是刚 `clone` 出来的 pid45）在 `trap_return()` 里、**SIE=0** 的情况下去 `lock()`
  → 睡下去 → 永远不会被唤醒。

还有第二个可疑点：`enable_supervisor_interrupt()` 是**无条件置位 SIE**，而
`kspin::SpinNoIrq` 的守卫在 `Drop` 时也是无条件开中断（而不是恢复保存的旧值）。
这破坏了"持锁期间中断一定关闭"的不变量：只要在持锁区间里发生过一次显式开中断，
时钟就可能打进来，中断/调度路径再去取同一把 `SpinNoIrq`（`SHARED_FRAMES`、`kernel_aspace`、
全局堆、挂载表、UART 控制台）就会在本核上自旋——**SIE=0 时的自旋正好等于"无输出 + 100 % CPU"**，
与观测完全一致。

### 13.3 现在能确定的与还不能确定的

确定：

* 卡点在 `trap_return()` —— 后面 420 s 无任何输出、无 trap、无 panic；
* CPU 在跑指令（`utime` 持续增长），不是在 `wfi`；
* 可复现：两次 `make run-rv` 停在同一位置、同一个 pid。

未确定（需要插桩或 gdb 才能钉死）：

* 到底是"睡在 `process_manager`/`pcb`/`aspace` 上"，还是"自旋在某个 `SpinNoIrq` 上"。
  区分方法很直接：在 `trap_return()` 的 6 个步骤之间各插一条 `trace_log!`，最后打印的那一条
  就指向具体对象；或者 `qemu -s -S` 后 gdb 读 PC/LR——落在 `kspin` 的
  `compare_exchange` 循环里就是自旋锁，落在 `WaitQueue::wait_until` 里就是睡眠锁。

### 13.4 修法（按代价从小到大）

1. **去掉 `trap_return()` 的锁链**：`aspace` 的 `Arc` 和 `page_table_root` 在 `TaskExtImpl` 里
   缓存一份（它们是 per-task 稳定的），`trap_return()` 直接读缓存，不再经过
   `process_manager`。这是最小、最对症的改动。
2. **收窄开中断的范围**：不要在整个 syscall 体外开中断，只在真正可能阻塞的地方（
   `axtask::sleep`、`WaitQueue::wait_until`、块设备等待）之前开、之后立刻关。
3. **修正 `IntrGuard` 语义**：保存并恢复进入时的 SIE，禁止在持锁区间无条件开中断；
   在 debug 构建里加断言"drop 时若 SIE=1 且本任务持锁 → panic"，让这类 bug 立刻暴露。
4. 兜底：把 `process_manager` 改成 `try_lock` + 让出重试，避免在关中断状态下无限等待
   （治标，但能让系统不整体停摆）。
"""


def section_boundary(ctx):
    return """
## 14. 边界：哪些算"内核改动"，哪些不算

| 类别 | 位置 | 证据 |
|---|---|---|
| 真正改过的内核模块 | `arceos/modules/axmm/src/{aspace.rs,cow.rs,backend/alloc.rs}` | 全仓扫描 `arceos/` 下的 `.rs`，带 `阶段 N` 标记的只有这三个（其余中文注释都在测试代码里、没有阶段标记） |
| 使用既有扩展点（未改内核） | `axtask::def_task_ext!` / `set_task_switch_hook` / `spawn_task`；`axfs` 的 `myfs` feature（`crate_interface`）；`axstd` 的 feature 开关 | 这些 API 在 `arceos/modules/{axtask,axfs}` 里是公开接口，本项目只是实现/调用方 |
| 新增的"内核态胶水层" | `compat/oscomp-runner/src/*`（%d 行） | 它是 `axstd` 的一个 app，不是 `arceos/modules` 里的模块 |
| 第三方补丁 | `compat/ext4_view`、`compat/virtio-drivers`（`[patch.crates-io]`） | 为了让 ext4 只读解析与 virtio 驱动能在 `no_std` 下用 |
| 构建期工具 | `patch_elf.py`（`make kernel-rv` 的最后一步） | 把 `PT_LOAD` 的 `p_physaddr` 降到 `p_vaddr & 0xffff_ffff`，否则 QEMU 10 加载不到 |

> 说明：仓库是单一提交（`%s`），没有上游历史可以逐行 diff，所以"是否改过内核"是用
> "中文注释 / `阶段 N` 标记 / 公开 API 使用点"这三条线索判定的。若要做严格对照，
> 需要拉取同版本 ArceOS 上游做 `diff -r`。

### 14.1 后续工作（按优先级）

1. **修 §13 的锁链**，让 `cyclictest` 跑完——它卡住了后面所有套件（`ltp`、`netperf` 根本没启动）。
2. 复测：`make suite file=basic`（应保持 32/32）→ `cyclictest` → `ltp` → `netperf`。
3. 把 `阶段 0` 的观测日志收进一个 `--verbose` 开关（现在的 `[TRACE] trap` 每条 trap 都打，
   既拖慢执行也淹没关键日志）。
4. 镜像与套件对齐：`lua/libctest/iozone/iperf/libcbench` 在 `sdcard-rv.img` 里缺失，
   要么换镜像，要么在 `test_runner.rs` 里给出明确的"镜像不含此套件"提示，而不是 `NotFound`。
5. 性能：`DiskReader` 的 32 KiB 预读可以按 inode 做顺序检测；ext4 目录查找可以缓存。
6. 多核：`platconfig` 里 `max-cpu-num = 1`，代码里大量 `SpinNoIrq` + 关中断假设都是单核成立的，
   真要 SMP 需要重做锁策略（尤其 §13 修完之后）。
""" % (ctx["loc"]["runner"], ctx["git"]["commit"])


def appendix_modules(ctx):
    rows = [("`%s`" % m["name"], m["loc"], m["purpose"] or "（无模块文档）")
            for m in ctx["modules"]]
    return """
## 附录 A：`arceos/modules` 清单（扫描自代码）

%s
""" % md_table(["模块", "Rust 行数", "`src/lib.rs` 首行文档"], rows)


def appendix_syscalls(ctx):
    cat_of = {}
    for cat, names in ctx["dispatch_groups"]:
        for n in names:
            cat_of[n] = cat
    by_num = {}
    for name, num in ctx["syscalls"].items():
        by_num.setdefault(num, []).append(name)

    rows = []
    for num in sorted(by_num):
        names = sorted(by_num[num], key=lambda n: (len(n), n))
        label = " / ".join("`%s`" % n[4:] for n in names)
        cats = []
        for n in names:
            c = cat_of.get(n, "—")
            if c not in cats:
                cats.append(c)
        rows.append((num, label, " / ".join(cats)))

    aliases = [names for names in by_num.values() if len(names) > 1]
    alias_txt = "，".join(" / ".join("`%s`" % n for n in sorted(g)) for g in aliases) or "（无）"
    unimpl = sorted(set(cat_of) - set(ctx["syscalls"]))
    return """
## 附录 B：syscall 全表（按系统调用号排序）

共 %d 个 `SYS_*` 常量，落在 **%d 个不同的调用号**上；分发里有 %d 个 `match` 分支。
其中每组是**同一个系统调用的两个宏名**（C 头文件里名字不同，实现只有一份）：%s。
所以"常量数"比"系统调用数"多。

%s
%s
""" % (len(ctx["syscalls"]), len(by_num), ctx["dispatch_count"], alias_txt,
       md_table(["nr", "syscall", "分发分类"], rows),
       ("\n> 分发里出现但常量表没解析到的：%s\n" % ", ".join(unimpl)) if unimpl else "")


def appendix_files(ctx):
    rows = [("`%s`" % p, n) for p, n in ctx["runner_files"][:20]]
    return """
## 附录 C：`compat/oscomp-runner` 源文件规模 TOP 20

%s

合计 %d 行（`.rs` + `.S` + `.asm` + `.ld`）。
""" % (md_table(["文件", "行数"], rows), ctx["loc"]["runner"])


def appendix_commands(ctx):
    targets = ctx["make_targets"]
    rows = [
        ("`make run-rv`", "编译内核 + 下载/准备镜像 + 启动 QEMU（本文件 §12 的实测就是这么跑的）"),
        ("`make kernel-rv`", "只编译，产出 `./kernel-rv`（末尾自动 `patch_elf.py`）"),
        ("`make suite file=basic`", "只跑指定套件（`file=` 名字见 `SUPPORTED_SUITES`）"),
        ("`make suite-all`", "跑全部套件"),
        ("`make run-system`", "用 `compat/tools/run-system-qemu.sh` 起完整系统盘"),
        ("`make info`", "打印当前 arch/套件/镜像等配置"),
        ("`make clean`", "清理构建产物"),
    ]
    available = set(targets)

    def target_of(cmd):
        parts = cmd.split("`")[1].split()
        return parts[1] if len(parts) > 1 else parts[0]

    rows = [(c, d) for c, d in rows if target_of(c) in available]
    return """
## 附录 D：常用命令

%s

Makefile 里可用的目标（扫描得到）：%s。
""" % (md_table(["命令", "作用"], rows), ", ".join("`%s`" % t for t in targets))


# ============================================================
# 组装
# ============================================================


def build_toc(markdown):
    """从 `## / ###` 标题生成 GitHub 风格锚点的目录。"""
    out = []
    for line in markdown.splitlines():
        m = re.match(r"^(#{2,3})\s+(.+)$", line)
        if not m:
            continue
        depth = len(m.group(1)) - 2
        title = m.group(2).strip()
        slug = re.sub(r"[^\w\u4e00-\u9fff\- ]", "", title.lower()).replace(" ", "-")
        out.append("%s- [%s](#%s)" % ("  " * depth, title, slug))
    return "\n".join(out)


def build_context(args):
    from datetime import datetime

    syscalls = scan_syscalls()
    groups = scan_dispatch_categories()
    modules_loc = rust_loc(ROOT / "arceos" / "modules")
    runner_loc = rust_loc(RUNNER)
    results = None
    if args.results:
        results = parse_results_log(args.results)
        if results is None:
            sys.stderr.write("warning: 读不到或解析不了 %s，§12 退回内置快照\n" % args.results)
    return {
        "now": datetime.now().strftime("%Y-%m-%d %H:%M"),
        "git": git_info(),
        "modules": scan_modules(),
        "patches": scan_custom_kernel_patches(),
        "syscalls": syscalls,
        "dispatch_groups": groups,
        "dispatch_count": sum(len(n) for _, n in groups),
        "suites": scan_suite_names()[0],
        "basics": scan_suite_names()[1],
        "make_targets": scan_make_targets(),
        "loc_rows": scan_loc_table(),
        "loc": {"modules": modules_loc, "runner": runner_loc},
        "syscall_loc": loc(SYSCALL_RS),
        "runner_files": scan_runner_files(),
        "artifacts": scan_artifacts(),
        "platconfig": scan_platconfig(),
        "paths": {"syscall": SYSCALL_RS},
        "results": results,
    }


SECTIONS = [
    section_positioning,
    section_boot,
    section_layout,
    section_task,
    section_process,
    section_mm,
    section_trap,
    section_syscall,
    section_elf,
    section_fs,
    section_devices,
    section_results,
    section_hang,
    section_boundary,
    appendix_modules,
    appendix_syscalls,
    appendix_files,
    appendix_commands,
]


def main(argv=None):
    ap = argparse.ArgumentParser(
        description="生成《ArceOS / oscomp-runner 内核实现说明》（事实扫描 + 人工叙述）")
    ap.add_argument("--out", default=str(ROOT / "docs" / "kernel-internals.md"),
                    help="输出路径（默认 docs/kernel-internals.md）")
    ap.add_argument("--results", default=None,
                    help="一份 `make run-rv` 的串口日志，用来填 §12 的实测结果")
    ap.add_argument("--stdout", action="store_true", help="只打印，不写文件")
    args = ap.parse_args(argv)

    ctx = build_context(args)
    body = "".join(fn(ctx) for fn in SECTIONS)
    title = section_title(ctx)
    # 目录包含 §0（标题章节里的一节），因此先拼出标题部分但不含目录本身
    toc = build_toc(title + "\n" + body)
    doc = "%s\n## 目录\n\n%s\n\n%s" % (title, toc, body)
    doc = re.sub(r"\n{3,}", "\n\n", doc)

    if args.stdout:
        sys.stdout.write(doc)
        return 0

    out = Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(doc, encoding="utf-8")
    n_lines = doc.count("\n") + 1
    print("wrote %s (%d lines, %s)" % (out, n_lines, fmt_bytes(len(doc.encode('utf-8')))))
    print("  syscalls: %d constants / %d dispatch arms, kernel modules: %d, patches: %d"
          % (len(ctx["syscalls"]), ctx["dispatch_count"],
             len(ctx["modules"]), len(ctx["patches"])))
    if not ctx["results"]:
        print("  note: --results 未给出，§12 使用内置实测快照")
    return 0


if __name__ == "__main__":
    sys.exit(main())










