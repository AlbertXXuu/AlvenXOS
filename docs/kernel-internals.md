# ArceOS / oscomp-runner 内核实现说明

> 历史实现快照。当前构建入口见[项目 README](../README.md)，整机复跑口径见[运行验收](ACCEPTANCE.md)。下面的模块数据和现场结论对应生成时的源码和工作区。
>
> 本文由 `tools/gen_kernel_doc.py` 生成，生成时间 2026-11-25 23:29。
> 代码基线：`32cff5e` — feat(oscomp-runner): 基于 arceos 的多进程运行时，清理无用代码（工作区有未提交改动）
> 文中的模块清单、syscall 表、文件规模、构建目标均由脚本扫描仓库得到；
> 结论性的"为什么/踩过的坑"部分来自实现注释与实测日志。

## 0. 一分钟版本

这个仓库做的事，一句话：**把 ArceOS（一个 unikernel 风格的 Rust 内核库）当成"内核框架"，
在它上面补齐了 Linux 的系统调用语义与进程抽象，使它能够直接运行官方赛题的 glibc 动态链接
用户态程序**（busybox、lua、libctest、cyclictest、ltp……）。

因此代码可以分成三层，改动量也几乎正好集中在这三层的边界上：

```text
┌─────────────────────────────────────────────────────────────────────┐
│ 用户态：官方赛题镜像 /sdcard 里的 glibc 程序                        │
│   busybox sh、lua、libctest、cyclictest、ltp ...                    │
│   + glibc 2.x（ld.so 动态链接，依赖 auxv / TLS / futex / 信号）     │
└──────────────────────────────────┬──────────────────────────────────┘
                                   │ ecall（123 个 syscall）+ 页错误 + 定时器中断
┌──────────────────────────────────┴──────────────────────────────────┐
│ compat/oscomp-runner：内核态胶水层（11.6k 行）                      │
│   trap/（trampoline、TrapContext、分发）  process.rs（PCB/线程组）  │
│   task.rs（信号/页错误/退出）      elf_loader.rs（PT_LOAD+auxv）    │
│   syscall.rs（3.9k 行，全部 syscall）    memfs/ext4_vfs/procfs/net  │
└──────────────────────────────────┬──────────────────────────────────┘
                                   │ 调用 axstd / axmm / axtask 的内核公开 API
┌──────────────────────────────────┴──────────────────────────────────┐
│ arceos/modules：真正的内核（ArceOS）                                │
│   axhal（页表/中断/定时器） axtask（TCB/调度） axmm（AddrSpace）    │
│   axfs（VFS） axnet（smoltcp） axdriver（virtio） axalloc axsync    │
└─────────────────────────────────────────────────────────────────────┘
```

关键数字：内核模块 14614 行；oscomp-runner（跑在内核态、但不是内核模块的胶水层）12996 行；
实现了 123 个 `SYS_*` 常量、123 个分发分支；用户态磁盘镜像 4.0 GiB，内核产物 2.0 MiB。

## 目录

- [0. 一分钟版本](#0-一分钟版本)
- [1. 项目定位：ArceOS 原本是什么，缺什么](#1-项目定位arceos-原本是什么缺什么)
- [2. 构建流水线与启动参数](#2-构建流水线与启动参数)
- [3. 两套页表与用户地址空间布局](#3-两套页表与用户地址空间布局)
- [4. 任务、调度与"任务扩展"](#4-任务调度与任务扩展)
- [5. 进程抽象：在内核里补出来的一层](#5-进程抽象在内核里补出来的一层)
  - [5.1 PCB 字段](#51-pcb-字段)
  - [5.2 生命周期](#52-生命周期)
- [6. 内存管理：`axmm` 是唯一被改动的内核模块](#6-内存管理axmm-是唯一被改动的内核模块)
  - [6.1 `AddrSpace` 增加了什么](#61-addrspace-增加了什么)
  - [6.2 CoW：帧的引用计数必须和页表放在一起](#62-cow帧的引用计数必须和页表放在一起)
  - [6.3 惰性分配](#63-惰性分配)
- [7. 特权级切换：trampoline、TrapContext 与 sstatus](#7-特权级切换trampolinetrapcontext-与-sstatus)
  - [7.1 TrapContext 布局](#71-trapcontext-布局)
  - [7.2 `sstatus` 三条定律（`app_init_context`）](#72-sstatus-三条定律app_init_context)
  - [7.3 trap 分发](#73-trap-分发)
- [8. 系统调用层（`syscall.rs`，5614 行）](#8-系统调用层syscallrs5614-行)
  - [8.1 返回值与 errno：一个必须转换的坑](#81-返回值与-errno一个必须转换的坑)
  - [8.2 几个"看起来简单，其实有语义"的实现](#82-几个看起来简单其实有语义的实现)
- [9. ELF 加载与 glibc 兼容（`elf_loader.rs`）](#9-elf-加载与-glibc-兼容elf_loaderrs)
  - [9.1 用户栈与 auxv](#91-用户栈与-auxv)
- [10. 文件系统：只读 ext4 + 内存覆盖层](#10-文件系统只读-ext4--内存覆盖层)
  - [10.1 根文件系统是怎么接进去的](#101-根文件系统是怎么接进去的)
  - [10.2 `ext4_vfs.rs`：把 ext4_view 包成 `VfsOps`](#102-ext4_vfsrs把-ext4_view-包成-vfsops)
  - [10.3 memfs：只读根上的"写"](#103-memfs只读根上的写)
  - [10.4 `/proc`](#104-proc)
- [11. 设备与网络](#11-设备与网络)
  - [11.1 设备：发现、注册、设备节点与中断](#111-设备发现注册设备节点与中断)
  - [11.2 网络：BSD socket 外壳 + smoltcp 内核](#112-网络bsd-socket-外壳--smoltcp-内核)
- [12. 实测结果](#12-实测结果)
  - [12.1 通过的](#121-通过的)
  - [12.2 跳过的](#122-跳过的)
  - [12.3 卡住的](#123-卡住的)
- [13. 卡死分析：`cyclictest` 停在哪里](#13-卡死分析cyclictest-停在哪里)
  - [13.1 先把位置夹住](#131-先把位置夹住)
  - [13.2 谁有可能正持着这些锁？](#132-谁有可能正持着这些锁)
  - [13.3 现在能确定的与还不能确定的](#133-现在能确定的与还不能确定的)
  - [13.4 修法（按代价从小到大）](#134-修法按代价从小到大)
- [14. 边界：哪些算"内核改动"，哪些不算](#14-边界哪些算内核改动哪些不算)
  - [14.1 后续工作（按优先级）](#141-后续工作按优先级)
- [15. 进程模型的六个维度（本轮补全）](#15-进程模型的六个维度本轮补全)
  - [15.1 实体：凭证、控制终端、subreaper](#151-实体凭证控制终端subreaper)
  - [15.2 状态机：Stopped 与 Traced](#152-状态机stopped-与-traced)
  - [15.3 资源所有权](#153-资源所有权)
  - [15.4 事件机制：poll / epoll / 事件 fd](#154-事件机制poll--epoll--事件-fd)
  - [15.5 可观测性](#155-可观测性)
  - [15.6 隔离与安全：明确"不支持"](#156-隔离与安全明确不支持)
  - [15.7 仍然缺的](#157-仍然缺的)
- [附录 A：`arceos/modules` 清单（扫描自代码）](#附录-aarceosmodules-清单扫描自代码)
- [附录 B：syscall 全表（按系统调用号排序）](#附录-bsyscall-全表按系统调用号排序)
- [附录 C：`compat/oscomp-runner` 源文件规模 TOP 20](#附录-ccompatoscomp-runner-源文件规模-top-20)
- [附录 D：常用命令](#附录-d常用命令)

## 1. 项目定位：ArceOS 原本是什么，缺什么

ArceOS 是一个 **unikernel**：它把内核当成一组库（`arceos/modules/*`），应用和内核链接进同一个
地址空间、跑在同一个特权级（S-mode）里，没有系统调用、没有进程、没有用户态页表。它的强项是
组件齐全（页表、调度、VFS、smoltcp、virtio 驱动、分配器），弱项恰好是赛题需要的那部分：

| ArceOS 有 | 赛题需要但 ArceOS 没有 |
|---|---|
| 地址空间抽象 `AddrSpace` + Sv39 页表 | 每个进程一套独立页表，fork 时复制/共享 |
| 任务 `TaskInner` + 抢占式调度 + `WaitQueue` | 进程 / 线程组 / PID / 父子关系 / 僵尸与 wait4 |
| VFS trait（`axfs_vfs`）+ `File` 抽象 | fd 表、`dup/pipe/socketpair/fcntl`、`/proc`、只读根上的写入 |
| `axhal` 定时器、中断、PLIC | U-mode 陷入入口、`sret` 返回、`sstatus`/`satp` 切换 |
| smoltcp 协议栈 | BSD socket 语义（`socket/bind/listen/accept/connect/...`） |
| 无 | ELF 动态链接加载、`auxv`、glibc 所需的 TLS/`AT_RANDOM` |
| 无 | 信号：`sigaction/sigreturn/sigaltstack/kill/tgkill/futex` 唤醒 |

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

| 代码块 | Rust 行数 |
|---|---|
| arceos/modules（ArceOS 内核模块） | 14614 |
| arceos/ulib/axstd（std 兼容层） | 1642 |
| compat/oscomp-runner（内核胶水层） | 12996 |
| compat/virtio-drivers（驱动补丁） | 10010 |

## 2. 构建流水线与启动参数

`make run-rv` 背后是三级嵌套的构建（`Makefile` → `compat/tools/build_runner.sh` →
ArceOS 自己的 `arceos/Makefile`），最后还有一次 **ELF 修补**：

```text
make run-rv
 └─ make kernel-rv                       # Makefile
     ├─ make build-kernel arch=riscv64 output=kernel-rv AXLOG_LEVEL=debug
     │   └─ compat/tools/build_runner.sh riscv64 build
     │       └─ make -C arceos A=compat/oscomp-runner ARCH=riscv64 BUS=mmio \
     │              LOG=warn OUT_CONFIG=.axconfig-riscv64.toml \
     │              PLAT_CONFIG=platconfig/riscv64-qemu-virt.toml \
     │              FEATURES=alloc,fs,myfs,paging,irq,multitask build
     │           └─ cargo build --target riscv64gc-unknown-none-elf
     │              → compat/oscomp-runner/oscomp-runner_*.elf
     └─ python3 patch_elf.py kernel-rv    # p_paddr := p_vaddr & 0xffff_ffff
```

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

| 配置项 | 值 |
|---|---|
| max-cpu-num | `1` |
| phys-memory-base | `0x8000_0000` |
| phys-memory-size | `0x4000_0000` |
| kernel-base-paddr | `0x8080_0000` |
| kernel-base-vaddr | `"0xffff_ffc0_8080_0000"` |
| phys-virt-offset | `"0xffff_ffc0_0000_0000"` |
| timer-frequency | `10_000_000` |

| 产物 | 大小 | 说明 |
|---|---|---|
| `kernel-rv` | 2.0 MiB | RISC-V 内核 ELF（paddr 修补后） |
| `sdcard-rv.img` | 4.0 GiB | 赛题 ext4 根文件系统（内核侧只读，写走 memfs 覆盖层） |
| `kernel-la` | 813.8 KiB | LoongArch 产物（当前不关注） |

片上资源很窄：**单核**、1 GiB 物理内存。定时器每 10 ms 触发一次
（`TICK_INTERVAL_NANOS = 10_000_000`），经 SBI `set_timer` 重新装载，这就是整个系统的抢占节拍。
单核 + 关中断临界区，也直接决定了 §13 那个卡死问题的性质。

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

```text
0x0000_0000   ┌────────────────────────────────────┐
              │ 空页（NULL 保护，未映射）          │
0x0001_0000   ├────────────────────────────────────┤
              │ 主程序 PT_LOAD（代码/数据/只读库） │  ← PIE bias = 0x1_0000；非 PIE 程序 bias = 0
  heap_base   ├────────────────────────────────────┤
              │ brk 堆（向上长）                   │  ← 起点 = align_up_4k(主程序最高 PT_LOAD 末尾)
0x1000_0000   ├────────────────────────────────────┤
              │ mmap(NULL) arena                   │  ← 下界 = user_mmap_base()；起点 = max(0x1000_0000, mmap_top)
   mmap_top   ├────────────────────────────────────┤
              │ 空洞（brk / mmap 都还没用到）      │
0x3E00_0000   ├────────────────────────────────────┤
              │ user stack（1 MiB，向低地址长）    │  ← user_mmap_top() = user_stack_top() - 1 MiB
0x3F00_0000   └────────────────────────────────────┘  ← user_stack_top()

0x3FFF_D000     sigtrampoline 页（4 KiB，`ecall SYS_rt_sigreturn` 跳板）
0x3FFF_E000     trap context 页（4 KiB，每线程一页，`sscratch` 指向它）
0x3F_FFFF_F000  TRAMPOLINE 页（`__alltraps`/`__restore`，无 U 位，S-mode 执行）
0x4000_0000     ld.so 的 bias（动态链接程序的 interpreter 映射在 1 GiB 处）
0x40_0000_0000  用户地址空间上界（Sv39 用户半区 2^38）
0xFFFF_FFC0_0000_0000  直接映射区起点（phys-virt-offset）
0xFFFF_FFC0_8080_0000  内核镜像（kernel-base-vaddr，每个用户页表都复制了一份）
```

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

## 6. 内存管理：`axmm` 是唯一被改动的内核模块

扫描整个 `arceos/` 目录，**既带中文注释、又带 `阶段 N` 标记（即相对上游被手工改过）的 Rust
文件只有 3 个**，全在 `axmm` 里：

| 文件 | 行数 | `阶段 N` 标记行数 |
|---|---|---|
| `arceos/modules/axmm/src/aspace.rs` | 745 | 8 |
| `arceos/modules/axmm/src/backend/alloc.rs` | 143 | 1 |
| `arceos/modules/axmm/src/cow.rs` | 78 | 1 |

> 另外 `arceos/modules/axfs-ng/tests/test_fs.rs` 里也有中文注释，但只是测试代码的说明文字、没有 `阶段 N` 标记，不计入改动点。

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
| `0x110` | `kernel_satp`（已带 Sv39 模式位：`(8 << 60) \| (root >> 12)`） |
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

## 8. 系统调用层（`syscall.rs`，5614 行）

结构非常直白：一张 `pub const SYS_xxx: usize = N;` 常量表（123 个）+ 一个 `match sys_num` 的巨型
分发（123 个分支）+ 每个 syscall 一个 `fn sys_xxx(...) -> AxResult<isize>`。没实现的一律
`axlog::warn!` 后返回 `AxError::Unsupported`（用户态看到 `-ENOSYS`），这就是"缺功能但不崩"的兜底。

| 分类 | 数量 | syscall |
|---|---|---|
| `Process management` | 17 | `CLONE`, `EXECVE`, `WAITPID`, `EXIT`, `EXIT_GROUP`, `GETPID`, `GETPPID`, `GETUID`, `GETEUID`, `GETGID`, `GETEGID`, `SETPRIORITY`, `UMASK`, `SETPGID`, `GETPGID`, `GETSID`, `SETSID` |
| `Memory` | 4 | `BRK`, `MMAP`, `MUNMAP`, `MPROTECT` |
| `I/O` | 19 | `READ`, `WRITE`, `READV`, `WRITEV`, `PREAD64`, `PWRITE64`, `OPENAT`, `CLOSE`, `DUP`, `DUP3`, `FCNTL`, `LSEEK`, `IOCTL`, `FSTAT`, `NEWFSTATAT`, `STATX`, `FACCESSAT`, `FACCESSAT2`, `GETDENTS64` |
| `File system` | 20 | `CHDIR`, `GETCWD`, `MKDIRAT`, `UNLINKAT`, `LINKAT`, `RENAMEAT`, `PIPE2`, `MOUNT`, `UMOUNT2`, `SYMLINKAT`, `READLINKAT`, `FCHMODAT`, `FCHMOD`, `FCHOWNAT`, `FCHOWN`, `TRUNCATE`, `FTRUNCATE`, `FSYNC`, `FDATASYNC`, `FLOCK` |
| `Time` | 9 | `GETTIMEOFDAY`, `TIMES`, `CLOCK_GETTIME`, `CLOCK_GETRES`, `NANOSLEEP`, `CLOCK_NANOSLEEP`, `GETRUSAGE`, `SYSINFO`, `UTIMENSAT` |
| `Signal` | 11 | `KILL`, `TKILL`, `TGKILL`, `SIGACTION`, `RT_SIGACTION`, `SIGPROCMASK`, `RT_SIGPROCMASK`, `SIGRETURN`, `RT_SIGRETURN`, `RT_SIGPENDING`, `SIGALTSTACK` |
| `Network` | 16 | `SOCKET`, `BIND`, `LISTEN`, `ACCEPT`, `ACCEPT4`, `CONNECT`, `SENDTO`, `RECVFROM`, `SEND`, `RECV`, `SHUTDOWN`, `GETSOCKNAME`, `GETPEERNAME`, `SETSOCKOPT`, `GETSOCKOPT`, `SOCKETPAIR` |
| `Scheduling` | 2 | `YIELD`, `SCHED_YIELD` |
| `Other` | 25 | `GETTID`, `UNAME`, `SET_TID_ADDRESS`, `PRCTL`, `PRLIMIT64`, `RSEQ`, `MEMBARRIER`, `SET_ROBUST_LIST`, `MLOCK`, `MUNLOCK`, `GET_ROBUST_LIST`, `FUTEX`, `SCHED_SETAFFINITY`, `SCHED_GETAFFINITY`, `SCHED_SETSCHEDULER`, `SCHED_GETSCHEDULER`, `SCHED_SETPARAM`, `SCHED_GETPARAM`, `SCHED_GET_PRIORITY_MAX`, `SCHED_GET_PRIORITY_MIN`, `MADVISE`, `MSYNC`, `SYNC`, `RISCV_FLUSH_ICACHE`, `GETRANDOM` |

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

```
stack_top ──► ┌───────────────────────────────────────┐
              │ strings: argv/envp/execfn             │
              ├───────────────────────────────────────┤
              │ AT_NULL      (0, 0)                   │
              │ AT_EXECFN    (31, ptr)                │
              │ AT_RANDOM    (25, ptr)                │  ← 16 字节随机数，glibc 的 stack canary 用
              │ AT_SECURE    (23, 0)                  │
              │ AT_CLKTCK    (17, 100)                │
              │ AT_HWCAP     (16, 0)                  │
              │ AT_PLATFORM  (15, ptr)                │  ← "riscv64"
              │ AT_EGID/GID/EUID/UID (14/13/12/11, 0) │
              │ AT_ENTRY     (9, main_entry)          │
              │ AT_FLAGS     (8, 0)                   │
              │ AT_BASE      (7, interp_bias)         │  ← ld.so 的加载基址，静态程序为 0
              │ AT_PAGESZ    (6, 4096)                │
              │ AT_PHNUM/PHENT/PHDR (5/4/3)           │
              ├───────────────────────────────────────┤
              │ envp[] 以 NULL 结尾                   │
              │ argv[] 以 NULL 结尾                   │
              │ argc                                  │  ← sp 指向这里
stack_top - N └───────────────────────────────────────┘
```

`AT_RANDOM` 那 16 字节不是可选项：glibc 启动时用它初始化 TLS 里的 canary，缺了它（或指向不可读
内存）会在 `__libc_start_main` 里立刻挂掉。`AT_PHDR` 必须指向**已经映射的用户地址**，所以
`load_elf_image` 里专门算了"`e_phoff` 落在哪个 LOAD 段的什么偏移"。

栈本身是 `map_alloc(..., populate=true)` 一次性映射 1 MiB（`layout::USER_STACK_SIZE`），而不是
惰性——因为 `execve` 马上要往里写 argv，惰性映射会让内核写用户栈时缺页，而那个上下文里没有
"用户态 trap"可以重试。注意 `config.rs` 里还有一个同名但**没人用**的 `USER_STACK_SIZE = 8 MiB`，
真正生效的是 `process::layout` 里那个 1 MiB 常量（`RLIMIT_STACK` 也报这个值）。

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
`/proc/thread-self`、`/proc/<tgid>` 这些目录，以及 `/proc/self/{exe,cmdline,comm,stat,status}`、
`/proc/meminfo`、`/proc/devices` 和 `/proc/interrupts`；`/proc/self/exe` 在 `sys_readlinkat`
里特殊处理。内容直接从 PCB 里取（`argv`、程序名、pid/ppid 等），`meminfo` 从分配器统计里取，
`devices` / `interrupts` 由 `drivers/` 渲染（见 §11.1）。

为什么值得做？因为很多程序（busybox 的 `ps`、glibc 的某些初始化、测试框架自己）会读 `/proc`，
读到 `ENOENT` 只是"降级"，但读到**半个文件**或**格式不对的 stat** 就会解析失败甚至崩。

## 11. 设备与网络

### 11.1 设备：发现、注册、设备节点与中断

设备这条路有**三层**，各管一件事：

| 层 | 位置 | 做什么 |
|---|---|---|
| 发现 + 驱动 | `arceos/modules/axdriver` | 扫描 MMIO/PCI 槽位，把探测到的设备装进 `AllDevices` |
| 子系统接管 | `axfs` / `axnet` / `axdisplay` | 块设备挂根文件系统、网卡交给 smoltcp |
| 用户态可见 | `compat/oscomp-runner/src/drivers/` | 设备注册表、`/dev/*` 节点、`/proc/{devices,interrupts}` |

**发现**：项目用 `bus-mmio`，`platconfig` 里的 `virtio-mmio-ranges`（`0x1000_0000` 起的
8 个 4 KiB 槽位）由 `AllDevices::probe_bus_devices()` 逐个 `DriverProbe::probe_mmio()`；
每个槽位先读 virtio magic/version/device-id，再按 `DeviceType` 派给
`VirtIoNet`/`VirtIoBlk`。设备模型是 `dyn`（`AxDeviceEnum` + `Box<dyn ...Ops>`），
所以一块盘 + 一块网卡可以同时在。

**驱动注册**：`register_block_driver!` / `register_net_driver!` 宏把
`Driver` + `Device` 类型塞进 `for_each_drivers!` 的展开列表，`init_drivers()`
遍历这张表调用 `probe_*`。新增一种设备 = 加一行宏 + 一个 `DriverProbe` 实现，
不需要改任何调用方。探测结果随后被**拿走**：`axfs::init_filesystems` 取第一块盘
（`take_one()`）挂根，`axnet::init_network` 取第一块网卡配 `eth0`。

后面这一步就是缺口：盘和网卡都被子系统持有，用户态**看不到**它们 ——
`open("/dev/urandom")` 是 `ENOENT`，`/proc/devices` 是 `ENOENT`，
`/proc/interrupts` 也是。`drivers/` 补的就是这一段：

* **`chardev.rs`**：`CharDevice`（= `file_operations`）+ `CharNode`（= `dev_t` + 驱动指针）。
  节点是静态表，`open` 时 `lookup()` 一次，之后 `FdKind::Char(&'static CharNode)`
  直接把驱动带在 fd 上，读写路径不再查表。已实现：

  | 节点 | dev_t | 语义 |
  |---|---|---|
  | `/dev/null` | 1:3 | 读 EOF，写丢弃 |
  | `/dev/zero` | 1:5 | 读全零，写丢弃 |
  | `/dev/full` | 1:7 | 读 EOF，写 `ENOSPC` |
  | `/dev/random`、`/dev/urandom` | 1:8、1:9 | xorshift64* DRBG（不阻塞：没有熵池可等） |
  | `/dev/tty`、`/dev/console` | 5:0、5:1 | 读写串口；`is_tty() = true` |

  DRBG 只有一份：`getrandom(2)`、`AT_RANDOM`（auxv 里那 16 字节）和
  `/dev/urandom` 都走 `chardev::random_bytes()`，否则"从 `/dev/urandom` 取的种子"
  和"内核给的随机数"会是两条不相干的序列。

* **`blockdev.rs`**：`myfs.rs` 挂载时把 `Arc<Mutex<AxDisk>>` 再登记一份（同一个
  `AxDisk`，同一组 virtio 队列），于是有了 `/dev/vda`：`read`/`pread`/`lseek`
  按字节偏移，`fstat` 报 `S_IFBLK` + 真实 `st_rdev` + 容量，
  `ioctl(BLKGETSIZE64/BLKSSZGET)` 报容量与块大小。**写**一律 `EROFS`（根分区是
  `ext4_view` 只读，让写在 virtio 队列里悄悄失败反而更难查）。`BLKGETSIZE64`
  在非块设备 fd 上返回 `ENOTTY`，与 Linux 一致。

* **`irqstat.rs`**：中断的"可观测层"（见下）。

**中断**同样是三层：硬件层（PLIC 的 enable/claim/complete）、处理函数表、
计数层。RISC-V 上 PLIC 驱动是**本项目自己写的**（`plic.rs`）：上游
`axplat-riscv64-qemu-virt/src/irq.rs` 的 `set_enable()` 只有一句 `warn!`，
所以 `sie.SEIE` 打开也没用 —— 每个源的 enable 位始终是 0，`S_EXT` 永远不来。
现在的路径是：

```
S_EXT → __alltraps → trap_handler → IRQ_S_EXTERNAL
      → irq::handle_external()        (claim 循环，最多 MAX_IRQS 次)
      → irqstat::bump(irq)            (原子加，不碰锁)
      → HANDLERS[irq]()               (UART0 RX → 16550 FIFO → 环形缓冲)
      → plic::complete(irq)           (不 complete 就会被永久屏蔽)
```

`irq::register(irq, "uart0", handler)` 同时把名字写进 `irqstat`；没有任何处理器
却被交付的中断计入 `MIS`。LoongArch 目前只使能了时钟线（`ECFG`），所以那边
`/proc/interrupts` 只有 `timer` 一行 —— 这是实情，不是漏写。

**`/proc` 出口**：`/proc/devices` 按 Linux 格式列 `Character devices:` /
`Block devices:` / `Network devices:`，`/proc/interrupts` 是
`CPU0` + `<irq>: <count> <name>`（时钟中断按 Linux 习惯写成 `LOC:`，因为它是
本地定时器而不是 PLIC 源），末尾 `ERR`/`MIS`。两者都是系统级文件，
和 `/proc/meminfo` 一样在 `procfs::lookup/content` 里按需生成。

**syscall 接线**：`open` 先查字符设备表、再查块设备表（都在 `memfs` 存在性检查
之前，因为 `/dev/*` 并不是真的文件）；`read`/`write` 走驱动；
`fstat` 报 `S_IFCHR`/`S_IFBLK` 与 `rdev`；`lseek` 对 `/dev/vda` 用容量做
`SEEK_END`；`poll` 问驱动的 `ready()`；`ioctl(TCGETS)` 只对终端返回成功 ——
`isatty(3)` 正是靠这个 `ENOTTY` 判断的。

已知缺口：没有 `mknod`（设备节点是静态表）、没有 pty/`/dev/pts`、没有热插拔；
网卡仍然靠 `poll_interfaces()` 轮询而不是中断（虚拟化下轮询已经够快，接中断要处理
"中断里调 smoltcp"的锁序）；LoongArch 的串口输入还没接管。

### 11.2 网络：BSD socket 外壳 + smoltcp 内核

`net.rs`（约 1400 行）把 `axstd::net`（`TcpListener` / `TcpStream` / `UdpSocket`，底层是
`axnet` + smoltcp）包装成 Linux socket：

| 层 | 做的事 |
|---|---|
| `sys_socket/bind/listen/accept4/connect/shutdown/sendto/recvfrom/sendmsg/recvmsg/...` | 参数校验、`sockaddr`/`msghdr`/`iovec` 与用户内存互拷、fd 分配 |
| `Socket::{Tcp,Udp}` | 每类一个状态机：TCP 是 `Idle{bound}` → `Listener`/`Stream`/`Closed`，UDP 是 `Idle` → `Bound` |
| socket 表 | socket **不在** `FdKind` 里，而是 `FdTable::sockets`（有 `CLOEXEC/NONBLOCK`，没有 path/offset）；`dup/close/fcntl/poll` 两套表都认识 |
| `socketpair` | 不走网络栈：两个 `MemPipe` 互相接上，语义等价于 `AF_UNIX` 流式套接字 |

几个关键决定：

* `socket()` 只登记状态，**不创建网络对象**；UDP 要等 `bind()`、TCP 要等 `listen()`/`connect()`
  才真正落到 smoltcp 上。老实现是在 `socket()` 里直接 `bind+listen` 一个随机端口，于是
  `bind(0.0.0.0:5555)` 成了空操作——服务器实际监听的端口和它自己打印的不是一个。
* `send`/`recv` 在 riscv64/loongarch64 的 asm-generic ABI 里**不存在**：211/212 是
  `sendmsg`/`recvmsg`。glibc 的 `send()`/`recv()` 发的是 `sendto`/`recvfrom`，所以那两条实现对了
  普通程序就能跑；反过来，把 `sendmsg` 当 `send` 解释会让参数整体错位。
* `poll`/`select`/`epoll` 以前对 socket fd 一律回 `POLLNVAL`（`poll_once` 只查文件表），
  事件循环一上来就断；现在走 `Socket::poll_state()`，内部全用 `try_lock`——"另一个线程正阻塞在
  这个 socket 的 `read` 里"不该把 `poll` 一起带住。
* `SOCK_NONBLOCK` / `fcntl(F_SETFL, O_NONBLOCK)` 必须**下发到 socket 本身**，否则阻塞发生在
  axnet 内部，fd 表里的标志位毫无作用。
* `TCP_NODELAY` 经 `arceos_api` 一路加到 `axnet::TcpSocket::set_nodelay()`（顺手修了上游把它写成
  反向开关的 bug）；`SO_REUSEADDR`/`SO_KEEPALIVE`/`SO_RCVTIMEO` 这类"只接受不生效"——smoltcp 的
  缓冲区在 socket 创建时定死，也没有 keepalive/超时机制，但程序设置它们时不能报错。

服务端能工作，靠的是 L4 补的一个洞：smoltcp 没有 accept 队列，SYN 到达时**必须**已经有一个
`tcp::Socket` 处于 listen 状态，而创建它需要 `&mut SocketSet`——那正是 `iface.poll()` 全程占着
的东西。所以 `axnet` 的 `InterfaceWrapper::poll()` 现在先 `pump_rx()` 把网卡里的帧拷进
`DeviceWrapper::rx_queue`，逐帧 snoop（`snoop_tcp_packet` 之前是死代码）再交给 `iface.poll()`。
顺带修掉两个坑：重传的 SYN 不再重复建 socket（否则一条连接会被 `accept()` 吐出两个 fd）；
`ListenTable::accept()` 也不再"拿着端口锁去要 socket-set 锁"——那和 poll 路径的加锁顺序相反，
原本会 ABBA 死锁。L3 同时打开 smoltcp 的 IPv4 分片重组（64 KiB × 4 槽），大于 MTU 的 UDP 报文
不再被静默丢弃。

阻塞（`accept`/`connect`/`recv` 无数据）发生在 `axstd::net` 内部：轮询 `poll_interfaces()` + 让出
CPU，而不是在这里自旋；因此**任何 PCB 锁都不能跨过阻塞调用**，本模块只在拷用户内存时短暂持有。
已知近似：smoltcp 没有半关闭，`shutdown(SHUT_WR)` 按 `SHUT_RDWR` 处理；TCP 的 `MSG_PEEK` 直接
返回 `EOPNOTSUPP`（smoltcp 只能"取走"，不能"看一眼"）；`AF_UNIX` 只支持 `socketpair`；没有 IPv6
监听路径。

## 12. 实测结果

数据来源：内置快照（`make run-rv`，420 s 后被 timeout 终止；两次运行结果完全一致）

### 12.1 通过的

| 套件 | 退出码 |
|---|---|
| `busybox-glibc` | 0 |
| `basic-glibc` | 0 |

`basic-glibc` 是 32/32 全过（`test_runner.rs` 里 `BASIC_TESTS` 一共 32 项），包含 fork/execve/wait4/pipe/共享内存/信号等基础语义；
`busybox-glibc` 通过意味着 shell 能起来、`ls/cat/echo/mkdir` 这类工具链可用——这两项过了，说明“进程 + 文件 + 页表 + trap”这条主链路是通的。

### 12.2 跳过的

| 被跳过的套件 |
|---|
| lua-glibc（镜像里没有 lua，NotFound） |
| libctest-glibc（×3 个用例，NotFound / NotADirectory） |
| iozone-glibc（NotFound） |
| iperf-glibc（NotFound） |
| libcbench-glibc（NotFound） |
| unixbench-glibc（test_runner.rs 里硬编码跳过） |
| lmbench-glibc（test_runner.rs 里硬编码跳过） |

**这些 SKIP 不是内核 bug**：`lua`、`libctest`、`iozone`、`iperf`、`libcbench` 的
`SKIP` 原因是打开镜像里的路径时 `NotFound`/`NotADirectory` ——文件根本不在 `sdcard-rv.img` 里
（镜像版本和 `testsuits-for-oskernel` 的预期布局不一致）。`unixbench`/`lmbench` 则是
`test_runner.rs` 里硬编码跳过的。

### 12.3 卡住的

启动过的套件：`busybox`, `basic`, `lua`, `libctest`, `iozone`, `unixbench`, `iperf`, `libcbench`, `lmbench`, `cyclictest`

`cyclictest-glibc` **挂死**。最后一条业务日志（`axlog::warn!` 的输出，pid45）：

```
[dbg] thread 45 entered: sepc=0 sp=0 ra=0 tp=0 sstatus=Sstatus{bits:0}
```

它出现在 `switch: pid44 -> pid45` 之后（pid44 刚做完 `nr=115 clock_nanosleep`）。
之后 420 秒内**没有任何 `[TRACE] trap` 输出**——这一点很关键：如果 CPU 在用户态空转，
10 ms 一次的时钟中断必然会打印 trap 行；一行都没有，说明 CPU 停在**内核态**。
宿主侧采样也印证了：vCPU 线程 `state=R`，`utime` 在 3 秒内涨 202 tick（≈100% CPU），
**不是 `wfi` 空转，也不是 panic 停机**。

本次运行在超时（420 s）后被终止，线程 `45`（`sepc=0x0`）之后再无输出。

> `sepc=0 sp=0 ra=0` 不是线索：这是新任务 `TaskExtImpl.trap_cx` 的零值初态
> （`TrapContext::zeroed()`），`clone` 路径下它本来就是全零，之后才由 `trap_return()` 填。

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

## 14. 边界：哪些算"内核改动"，哪些不算

| 类别 | 位置 | 证据 |
|---|---|---|
| 真正改过的内核模块 | `arceos/modules/axmm/src/{aspace.rs,cow.rs,backend/alloc.rs}` | 全仓扫描 `arceos/` 下的 `.rs`，带 `阶段 N` 标记的只有这三个（其余中文注释都在测试代码里、没有阶段标记） |
| 使用既有扩展点（未改内核） | `axtask::def_task_ext!` / `set_task_switch_hook` / `spawn_task`；`axfs` 的 `myfs` feature（`crate_interface`）；`axstd` 的 feature 开关 | 这些 API 在 `arceos/modules/{axtask,axfs}` 里是公开接口，本项目只是实现/调用方 |
| 新增的"内核态胶水层" | `compat/oscomp-runner/src/*`（12996 行） | 它是 `axstd` 的一个 app，不是 `arceos/modules` 里的模块 |
| 第三方补丁 | `compat/ext4_view`、`compat/virtio-drivers`（`[patch.crates-io]`） | 为了让 ext4 只读解析与 virtio 驱动能在 `no_std` 下用 |
| 构建期工具 | `patch_elf.py`（`make kernel-rv` 的最后一步） | 把 `PT_LOAD` 的 `p_physaddr` 降到 `p_vaddr & 0xffff_ffff`，否则 QEMU 10 加载不到 |

> 说明：仓库是单一提交（`32cff5e`），没有上游历史可以逐行 diff，所以"是否改过内核"是用
> "中文注释 / `阶段 N` 标记 / 公开 API 使用点"这三条线索判定的。若要做严格对照，
> 需要拉取同版本 ArceOS 上游做 `diff -r`。

### 14.1 后续工作（按优先级）

> **2026-11 更新**：进程模型侧的缺口已在 §15 补全（凭证、控制终端、
> `Stopped`/`Traced`、`ptrace`、实时信号排队、rlimit 生效、`poll`/`epoll`/
> `eventfd`/`timerfd`/`signalfd`、`/proc` 字段与 `task/`、`TAG`）。下面保留
> 原始清单，并标注现状。

1. **修 §13 的锁链**，让 `cyclictest` 跑完——它卡住了后面所有套件
   （`ltp`、`netperf` 根本没启动）。**现状：未做**（进程模型改动不触碰
   `trap_return()` 的锁序）。
2. 复测：`make suite file=basic`（应保持 32/32）→ `cyclictest` → `ltp` →
   `netperf`。**现状：未做**（本轮只要求编译通过）。
3. 把 `阶段 0` 的观测日志收进一个 `--verbose` 开关（现在的 `[TRACE] trap` 每条 trap 都打，
   既拖慢执行也淹没关键日志）。**现状：未做**。
4. 镜像与套件对齐：`lua/libctest/iozone/iperf/libcbench` 在 `sdcard-rv.img` 里缺失，
   要么换镜像，要么在 `test_runner.rs` 里给出明确的"镜像不含此套件"提示，而不是 `NotFound`。
   **现状：未做**。
5. 性能：`DiskReader` 的 32 KiB 预读可以按 inode 做顺序检测；ext4 目录查找可以缓存。
   **现状：未做**。
6. 多核：`platconfig` 里 `max-cpu-num = 1`，代码里大量 `SpinNoIrq` + 关中断假设都是单核成立的，
   真要 SMP 需要重做锁策略（尤其 §13 修完之后）。**现状：未做**；本轮新增的
   `ProcModel`/`Session`/`RtQueue` 都复用同一套 `Mutex`，没有引入新的锁序（仍按
   `PCB -> ThreadGroup`、`PCB -> fd_table` 的顺序取锁）。


## 15. 进程模型的六个维度（本轮补全）

这一节记录一次"按维度补内容"的改造：骨架（线程组、进程组、会话、COW）
本来就在，缺的是每个维度里"只做了字段、没做语义"的部分。判定标准不是
"某个测试过了"，而是**设计上自洽**——每个维度都能回答"实体的输入参数是
什么、状态怎么迁移、资源归谁、事件怎么等、外部怎么看见"。

### 15.1 实体：凭证、控制终端、subreaper

| 实体 | 位置 | 补了什么 |
|---|---|---|
| `Cred` | `cred.rs` | uid/euid/suid/gid/egid/sgid/fsuid/fsgid；`setuid`/`seteuid`/`setreuid`/`setresuid`（gid 同理）、`setfsuid`/`setfsgid` 的完整校验语义 |
| `Session` | `cred.rs` + `ProcessManager::sessions` | 会话从"一个数字"变成**全系统唯一实体**：`ctty`（控制终端）与 `foreground`（前台进程组）挂在上面 |
| `subreaper` | `ProcModel::subreaper` | `prctl(PR_SET_CHILD_SUBREAPER)`；`mark_exited` 用 `find_subreaper()` 沿父链找最近的收养者，找不到才是 init |

闭环点：

* `getuid()` 家族现在读 `cred`，`/proc/<pid>/status` 的 `Uid:`/`Gid:` 读同一份数据；
* `kill`/`tgkill` 走 `check_signal_permission()`（root 或 real/effective/saved uid 匹配），
  "任何进程能杀任何进程"的时代结束；
* `setsid()` 新建会话实体；`TIOCSCTTY` 绑定终端、`TIOCSPGRP`/`TIOCGPGRP` 读写前台组；
  会话首进程退出时 `mark_exited` 给前台组发 `SIGHUP`（`nohup` 的机制来源）。

### 15.2 状态机：`Stopped` 与 `Traced`

```
                    fork
                      │
                      ▼
   ┌──────────►    Ready    ◄──────────┐
   │                 │                 │
   │ schedule        │                 │ SIGCONT / PTRACE_CONT
   │                 ▼                 │
 Blocked ◄──────  Running ──► Stopped ─┤
   │                 │  │              │
   │                 │  └─ ptrace ─► Traced
   │                 │                 │
   │                 └──── exit ───────┴──► Exited
```

* `ProcessState` 增加 `Stopped`/`Traced`；`task::stop_group` / `continue_group` 驱动迁移；
* 真正的挂起在 `task::stop_self_if_requested()`（trap 返回路径上），所以**连阻塞在
  syscall 里的线程也会在返回时停住**；
* `wait4(WUNTRACED|WCONTINUED)` 通过 `find_stopped_child` / `find_continued_child` 报告，
  `stop_reported` 保证停机事件只报一次；
* **SIGKILL 能杀掉已停的进程**：停机循环里先检查 `SIGKILL` 位，这是"停住的进程
  永久卡住"那个 bug 的修复点；
* 孤儿停止组：会话首进程退出时对组内 `Stopped` 成员发 `SIGCONT`，否则它们永远
  停着且无法回收。

### 15.3 资源所有权

| 资源 | 现在的语义 |
|---|---|
| `brk` / `mmap_top` | **进程级**：`sys_brk`/`sys_mmap` 更新后 `sync_group_mem()` 写穿到全组（多线程 `malloc` 不再可能重叠） |
| `RLIMIT_NOFILE` | 真正生效：`FdTable::alloc_entry` 到上限返回 `EMFILE`（限制值同步在 fd 表里） |
| `RLIMIT_NPROC` | 真正生效：`clone`/`fork` 到上限返回 `EAGAIN` |
| `RLIMIT_STACK` | `execve` 用它决定用户栈大小 |
| 实时信号 | `model.rt_pending: RtQueue` —— 32..=64 的信号**排队**，不再被位图折叠成 1 个；`sigqueue` 的 `si_value` 保得住 |
| CPU 时间 | trap 路径按 100 Hz tick 记账（用户态记 `utime`、内核态记 `stime`），`times`/`getrusage` 返回真实值 |

`prlimit64` 现在读写 PCB 上的 16 条 rlimit，非 root 只能降低硬限制（`EPERM`）。

### 15.4 事件机制：`poll` / `epoll` / 事件 fd

* `poll`/`ppoll` 原语：`fd_readiness()` 统一判定 pipe、socketpair、eventfd、timerfd、
  signalfd、stdin/stdout/null/zero/file 的就绪位；socket fd 不在文件表里，由 `poll_once()`
  单独走 `Socket::poll_state()`（`try_lock`，不会因为别的线程正阻塞在同一个 socket 上而卡住）。
  `poll_wait()` 做 5 ms 粒度的阻塞等待。
* `pselect6` 把三个 `fd_set` 转成 `pollfd` 数组复用同一套等待，写回时只保留就绪位。
* `epoll_create1` / `epoll_ctl` / `epoll_pwait`：兴趣列表 + 水平触发语义
  （`epoll_event` 按 packed 的 12 字节布局处理）。
* `eventfd2`（含 `EFD_SEMAPHORE`）、`timerfd_create/settime/gettime`（含 `TFD_TIMER_ABSTIME`）、
  `signalfd4`：把"计数器 / 超时 / 信号"变成可 `poll` 的 fd。

这一层的意义是模型性的：没有它，进程只能串行等一个 fd，"事件驱动"无从谈起。

### 15.5 可观测性

* `/proc/<pid>/stat`：52 个字段里现在填的是真实值 —— state（六态字母）、utime/stime、
  priority/nice、num_threads、starttime、vsize/rss、pending/blocked 掩码、tty_nr/tpgid、堆栈边界。
* `/proc/<pid>/status`：`Uid/Gid`（4 列）、`TracerPid`、`FDSize`、`SigQ`、`SigPnd`/`ShdPnd`/
  `SigBlk`/`SigIgn`/`SigCgt`、`Threads`、`VmSize/VmRSS`。
* `/proc/<pid>/task`：列出线程组里的每个 TID（`getdents64` 可读）。
* `/proc/sys/kernel/pid_max`、`/proc/sys/kernel/threads-max`。
* `ptrace`：`TRACEME`/`ATTACH`/`DETACH`/`CONT`/`SYSCALL`/`SINGLESTEP`、`PEEKTEXT`/`PEEKDATA`/
  `POKETEXT`/`POKEDATA`（经目标进程的 `aspace`）、`GETREGS`/`SETREGS`（`pc` + `x1..x31`）、
  `GETSIGINFO`/`SETOPTIONS`/`EVENTMSG`/`KILL`。

### 15.6 隔离与安全：明确"不支持"

| 能力 | 处理 |
|---|---|
| `unshare` / `setns` | `ENOSYS`（单命名空间视图） |
| `capget` / `capset` | `capget` 返回全 0 掩码；`capset` 返回 `EPERM`（没有 capability 拆分，root 即全权） |
| `prctl(PR_SET_SECCOMP)` | `EPERM` |
| `execve` 的 setuid 位 | **未启用**：需要文件系统权限位 + 属主语义（memfs 里没有 setuid 文件），逻辑位置在 `exec_keep()` 之后 |

态度：**不假装成功**。能优雅降级的给 0，真正需要隔离的返回 `ENOSYS`/`EPERM`。

### 15.7 仍然缺的

| 缺口 | 影响 |
|---|---|
| `CLONE_VFORK` | 常量存在，父进程不挂起 → `vfork()` 退化成 `fork()`（语义仍安全，只是多一次拷贝） |
| 实时信号的 `SA_SIGINFO` 载荷 | 队列里存了 `si_value`，但 `sigframe` 仍按 `handler(signum,0,0)` 调用（`rt_sigtimedwait` 能取到值） |
| 每进程优先级 | `nice` 只记账/上报，不改 axtask 调度 |
| `RLIMIT_CPU`/`RLIMIT_FSIZE` 等的强制 | 只有 `NOFILE`/`NPROC`/`STACK` 参与判定 |
| `robust_list` | 仍返回 0，持锁线程崩溃会导致锁不释放 |


## 附录 A：`arceos/modules` 清单（扫描自代码）

| 模块 | Rust 行数 | `src/lib.rs` 首行文档 |
|---|---|---|
| `axalloc` | 359 | [ArceOS](https://github.com/arceos-org/arceos) global memory allocator. |
| `axconfig` | 20 | Platform-specific constants and parameters for [ArceOS]. |
| `axdisplay` | 36 | [ArceOS](https://github.com/arceos-org/arceos) graphics module. |
| `axdma` | 237 | [ArceOS](https://github.com/arceos-org/arceos) global DMA allocator. |
| `axdriver` | 1199 | [ArceOS](https://github.com/arceos-org/arceos) device drivers. |
| `axfs` | 2081 | [ArceOS](https://github.com/arceos-org/arceos) filesystem module. |
| `axfs-ng` | 2625 | （无模块文档） |
| `axhal` | 884 | [ArceOS] hardware abstraction layer, provides unified APIs for |
| `axipi` | 190 | [ArceOS](https://github.com/arceos-org/arceos) Inter-Processor Interrupt (IPI) primitives. |
| `axlog` | 262 | Macros for multi-level formatted logging used by |
| `axmm` | 1212 | [ArceOS](https://github.com/arceos-org/arceos) memory management module. |
| `axnet` | 1581 | [ArceOS](https://github.com/arceos-org/arceos) network module. |
| `axns` | 534 | [ArceOS](https://github.com/arceos-org/arceos) namespaces module. |
| `axruntime` | 362 | Runtime library of [ArceOS](https://github.com/arceos-org/arceos). |
| `axsync` | 178 | [ArceOS](https://github.com/arceos-org/arceos) synchronization primitives. |
| `axtask` | 2854 | [ArceOS](https://github.com/arceos-org/arceos) task management module. |

## 附录 B：syscall 全表（按系统调用号排序）

共 123 个 `SYS_*` 常量，落在 **119 个不同的调用号**上；分发里有 123 个 `match` 分支。
其中每组是**同一个系统调用的两个宏名**（C 头文件里名字不同，实现只有一份）：`SYS_RT_SIGACTION` / `SYS_SIGACTION`，`SYS_RT_SIGPROCMASK` / `SYS_SIGPROCMASK`，`SYS_RT_SIGRETURN` / `SYS_SIGRETURN`，`SYS_SCHED_YIELD` / `SYS_YIELD`。
所以"常量数"比"系统调用数"多。

| nr | syscall | 分发分类 |
|---|---|---|
| 17 | `GETCWD` | File system |
| 23 | `DUP` | I/O |
| 24 | `DUP3` | I/O |
| 25 | `FCNTL` | I/O |
| 29 | `IOCTL` | I/O |
| 32 | `FLOCK` | File system |
| 34 | `MKDIRAT` | File system |
| 35 | `UNLINKAT` | File system |
| 36 | `SYMLINKAT` | File system |
| 37 | `LINKAT` | File system |
| 38 | `RENAMEAT` | File system |
| 39 | `UMOUNT2` | File system |
| 40 | `MOUNT` | File system |
| 45 | `TRUNCATE` | File system |
| 46 | `FTRUNCATE` | File system |
| 48 | `FACCESSAT` | I/O |
| 49 | `CHDIR` | File system |
| 52 | `FCHMOD` | File system |
| 53 | `FCHMODAT` | File system |
| 54 | `FCHOWNAT` | File system |
| 55 | `FCHOWN` | File system |
| 56 | `OPENAT` | I/O |
| 57 | `CLOSE` | I/O |
| 59 | `PIPE2` | File system |
| 61 | `GETDENTS64` | I/O |
| 62 | `LSEEK` | I/O |
| 63 | `READ` | I/O |
| 64 | `WRITE` | I/O |
| 65 | `READV` | I/O |
| 66 | `WRITEV` | I/O |
| 67 | `PREAD64` | I/O |
| 68 | `PWRITE64` | I/O |
| 78 | `READLINKAT` | File system |
| 79 | `NEWFSTATAT` | I/O |
| 80 | `FSTAT` | I/O |
| 81 | `SYNC` | Other |
| 82 | `FSYNC` | File system |
| 83 | `FDATASYNC` | File system |
| 88 | `UTIMENSAT` | Time |
| 93 | `EXIT` | Process management |
| 94 | `EXIT_GROUP` | Process management |
| 96 | `SET_TID_ADDRESS` | Other |
| 98 | `FUTEX` | Other |
| 99 | `SET_ROBUST_LIST` | Other |
| 100 | `GET_ROBUST_LIST` | Other |
| 101 | `NANOSLEEP` | Time |
| 113 | `CLOCK_GETTIME` | Time |
| 114 | `CLOCK_GETRES` | Time |
| 115 | `CLOCK_NANOSLEEP` | Time |
| 118 | `SCHED_SETPARAM` | Other |
| 119 | `SCHED_SETSCHEDULER` | Other |
| 120 | `SCHED_GETSCHEDULER` | Other |
| 121 | `SCHED_GETPARAM` | Other |
| 122 | `SCHED_SETAFFINITY` | Other |
| 123 | `SCHED_GETAFFINITY` | Other |
| 124 | `YIELD` / `SCHED_YIELD` | Scheduling |
| 125 | `SCHED_GET_PRIORITY_MAX` | Other |
| 126 | `SCHED_GET_PRIORITY_MIN` | Other |
| 129 | `KILL` | Signal |
| 130 | `TKILL` | Signal |
| 131 | `TGKILL` | Signal |
| 132 | `SIGALTSTACK` | Signal |
| 134 | `SIGACTION` / `RT_SIGACTION` | Signal |
| 135 | `SIGPROCMASK` / `RT_SIGPROCMASK` | Signal |
| 136 | `RT_SIGPENDING` | Signal |
| 139 | `SIGRETURN` / `RT_SIGRETURN` | Signal |
| 140 | `SETPRIORITY` | Process management |
| 153 | `TIMES` | Time |
| 154 | `SETPGID` | Process management |
| 155 | `GETPGID` | Process management |
| 156 | `GETSID` | Process management |
| 157 | `SETSID` | Process management |
| 160 | `UNAME` | Other |
| 165 | `GETRUSAGE` | Time |
| 166 | `UMASK` | Process management |
| 167 | `PRCTL` | Other |
| 169 | `GETTIMEOFDAY` | Time |
| 172 | `GETPID` | Process management |
| 173 | `GETPPID` | Process management |
| 174 | `GETUID` | Process management |
| 175 | `GETEUID` | Process management |
| 176 | `GETGID` | Process management |
| 177 | `GETEGID` | Process management |
| 178 | `GETTID` | Other |
| 179 | `SYSINFO` | Time |
| 198 | `SOCKET` | Network |
| 199 | `SOCKETPAIR` | Network |
| 200 | `BIND` | Network |
| 201 | `LISTEN` | Network |
| 202 | `ACCEPT` | Network |
| 203 | `CONNECT` | Network |
| 204 | `GETSOCKNAME` | Network |
| 205 | `GETPEERNAME` | Network |
| 206 | `SENDTO` | Network |
| 207 | `RECVFROM` | Network |
| 208 | `SETSOCKOPT` | Network |
| 209 | `GETSOCKOPT` | Network |
| 210 | `SHUTDOWN` | Network |
| 211 | `SEND` | Network |
| 212 | `RECV` | Network |
| 214 | `BRK` | Memory |
| 215 | `MUNMAP` | Memory |
| 220 | `CLONE` | Process management |
| 221 | `EXECVE` | Process management |
| 222 | `MMAP` | Memory |
| 226 | `MPROTECT` | Memory |
| 227 | `MSYNC` | Other |
| 228 | `MLOCK` | Other |
| 229 | `MUNLOCK` | Other |
| 233 | `MADVISE` | Other |
| 242 | `ACCEPT4` | Network |
| 259 | `RISCV_FLUSH_ICACHE` | Other |
| 260 | `WAITPID` | Process management |
| 261 | `PRLIMIT64` | Other |
| 278 | `GETRANDOM` | Other |
| 283 | `MEMBARRIER` | Other |
| 291 | `STATX` | I/O |
| 293 | `RSEQ` | Other |
| 439 | `FACCESSAT2` | I/O |

## 附录 C：`compat/oscomp-runner` 源文件规模 TOP 20

| 文件 | 行数 |
|---|---|
| `src/syscall.rs` | 5614 |
| `src/process.rs` | 1624 |
| `src/task.rs` | 871 |
| `src/net.rs` | 556 |
| `src/memfs.rs` | 517 |
| `src/elf_loader.rs` | 451 |
| `src/trap/mod.rs` | 427 |
| `src/test_elf_runner.rs` | 307 |
| `src/ext4_vfs.rs` | 306 |
| `src/procfs.rs` | 299 |
| `src/main.rs` | 228 |
| `src/test_runner.rs` | 213 |
| `src/trap/trap.S` | 126 |
| `src/myfs.rs` | 120 |
| `src/trap/context.rs` | 84 |
| `src/entry.rs` | 80 |
| `src/main_new.rs` | 75 |
| `src/linker.ld` | 65 |
| `src/trap_stub.rs` | 61 |
| `src/linker-loongarch.ld` | 53 |

合计 12996 行（`.rs` + `.S` + `.asm` + `.ld`）。

## 附录 D：常用命令

| 命令 | 作用 |
|---|---|
| `make run-rv` | 编译内核 + 下载/准备镜像 + 启动 QEMU（本文件 §12 的实测就是这么跑的） |
| `make kernel-rv` | 只编译，产出 `./kernel-rv`（末尾自动 `patch_elf.py`） |
| `make suite file=basic` | 只跑指定套件（`file=` 名字见 `SUPPORTED_SUITES`） |
| `make suite-all` | 跑全部套件 |
| `make run-system` | 用 `compat/tools/run-system-qemu.sh` 起完整系统盘 |
| `make info` | 打印当前 arch/套件/镜像等配置 |
| `make clean` | 清理构建产物 |

Makefile 里可用的目标（扫描得到）：`all`, `kernel-rv`, `kernel-la`, `build-kernel`, `build-suites-rv`, `build-suites-la`, `download-img-rv`, `download-img-la`, `disk-rv`, `disk-la`, `disk-images`, `suite`, `suite-all`, `run-system`, `clean`, `run-rv`, `kernel-rv-patched`, `docker-run-rv`, `run-la`, `info`, `docker`。
