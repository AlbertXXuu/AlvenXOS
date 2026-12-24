<p align="center"><img src="docs/contest/assets/hdu.png" alt="杭州电子科技大学" width="340"></p>

# AlvenXOS

<img src="docs/contest/assets/AlvenXOS-icon.png" alt="AlvenXOS" width="76" align="right">

AlvenXOS 是杭州电子科技大学团队基于 Rust 和 ArceOS 开发的双架构操作系统内核。它在 RISC-V 64 和 LoongArch64 上运行面向各自架构编译的 Linux 用户程序，共用一套进程、内存、文件和网络接口。

**[设计报告 · 167 页](docs/contest/design-report.pdf)** · [答辩预览 · 43 页](docs/contest/defense.pdf) · [下载 PPTX](docs/contest/defense.pptx) · [技术图解](docs/contest/figures/README.md) · [离线证据包](docs/contest/AlvenXOS-evidence.zip)

## 功能介绍

| 子系统 | 已实现的功能 |
| --- | --- |
| [文件系统](compat/oscomp-runner/src/memfs.rs) | 通过 VFS 管理路径、挂载点和打开文件。只读 [EXT4 根盘](compat/oscomp-runner/src/ext4_vfs.rs)支持按偏移读取，可写内存覆盖层的修改不会自动写回原盘。另有 EXT2、VFAT、tmpfs、procfs 和设备节点。 |
| [内存管理](arceos/modules/axmm/src/aspace.rs) | 缺页时按需分配物理页，支持共享零页、写时复制、共享映射、页面锁定和映射迁移。匿名页压缩仍处于实验阶段。 |
| [进程与调度](compat/oscomp-runner/src/process.rs) | 支持 fork、clone、exec、退出与等待。普通任务按派生关系分层调度，实时任务支持 FIFO 和 RR。 |
| [程序装载](compat/oscomp-runner/src/elf_loader.rs) | 装载 ELF 与动态解释器，建立初始用户栈。两种架构分别进入陷入处理，再交给[公共系统调用入口](compat/oscomp-runner/src/syscall.rs)。 |
| [通信与网络](compat/oscomp-runner/src/net.rs) | 支持信号、管道、System V 共享内存、消息队列和信号量，以及 IPv4、TCP、UDP、回环通信和 epoll。 |
| [设备与中断](compat/oscomp-runner/src/drivers/) | 支持串口、时钟、VirtIO 块设备与网卡。RV64 使用 VirtIO MMIO，LoongArch64 使用 VirtIO PCI。 |

[![AlvenXOS 内核架构及双架构平台入口](docs/contest/figures/01.svg)](docs/contest/figures/01.svg)

## 运行方式概览

[验收结果](#验收结果) · [模块性能](#内核设计与性能分析) · [开发历程](#开发历程) · [项目人员](#项目人员) · [完整目录](#目录结构)

要启动内核，请在 Linux 或 WSL2 中克隆本仓库，在仓库根目录完成构建，再为目标架构准备测试盘副本。

### 环境要求

- 构建工具包括 Bash、Git、GNU Make、GNU tar、binutils、Python 3.10 及以上版本和 Rustup。
- RV64 还需要 `riscv64-linux-gnu-gcc`、同前缀的 `objcopy` 和目标架构的 `libgcc_s.so.1`，详见[交叉工具检查第 6.2 节](docs/contest/review-4528038.md)。
- 整机运行需要对应的 QEMU 系统模拟器和固件。验收使用 QEMU 10.0.2、virt、单核、1 GiB 内存。

### 构建内核

```bash
rustup toolchain install nightly-2025-05-20 --profile minimal
rustup component add --toolchain nightly-2025-05-20 rust-src llvm-tools rustfmt clippy
rustup target add --toolchain nightly-2025-05-20 riscv64gc-unknown-none-elf loongarch64-unknown-none-softfloat
cargo +nightly-2025-05-20 install --locked --version 0.2.4 cargo-axplat
cargo +nightly-2025-05-20 install --locked --version 0.2.1 axconfig-gen
cargo +nightly-2025-05-20 install --locked --version 0.4.0 cargo-binutils
cargo +nightly-2025-05-20 fetch --locked --manifest-path compat/oscomp-runner/Cargo.toml
make all
```

首次构建需联网准备依赖。`make all` 在根目录生成 `kernel-rv` 和 `kernel-la`，也可用 `make kernel-rv` 或 `make kernel-la` 单独构建。

### 启动 QEMU

> 测试盘需另行准备。请将下方路径替换为对应架构的镜像副本。建议把原盘放在仓库外，`make clean` 会删除根目录中的默认镜像。

```bash
# RISC-V 64
FS_IMG=/path/to/sdcard-rv.img MEM=1G SMP=1 make run-system arch=riscv64

# LoongArch64
FS_IMG=/path/to/sdcard-la.img MEM=1G SMP=1 make run-system arch=loongarch64
```

[启动脚本](compat/tools/run-system-qemu.sh)将串口输出显示在当前终端。未设置 `FS_IMG` 时，脚本从仓库根目录读取同名测试盘。RV64 经 OpenSBI 启动，LoongArch64 经 RAM 跳板进入内核。两条路径都从 VirtIO 块设备读取用户程序。

默认内核与专项验收内核启用的测例不同。复现下表请按[整机复现说明](docs/contest/p0/README.md)准备镜像并运行专项脚本。`make suite` 使用宿主机的用户态 QEMU，无法验证本内核的启动过程。

## 验收结果

### 双架构同版验收

[实测版本 8c7db19](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/8c7db1957dd056c141322cb84e442fb6de1c8753) 按架构各冷启动一次，依次运行 glibc 和 musl 程序。点击组合名称可查看原始串口记录。

| 架构与 C 库 | Basic 程序 | 定向 LTP 用例 | Netperf 有效测项 | 清理后残留任务 |
| --- | ---: | ---: | ---: | ---: |
| [RV64 · glibc](docs/contest/p0/rv.txt#L161) | 32/32 | 5/5 | 5/5 | 0 |
| [RV64 · musl](docs/contest/p0/rv.txt#L706) | 32/32 | 5/5 | 5/5 | 0 |
| [LoongArch64 · glibc](docs/contest/p0/la.txt#L95) | 32/32 | 5/5 | 5/5 | 0 |
| [LoongArch64 · musl](docs/contest/p0/la.txt#L648) | 32/32 | 5/5 | 5/5 | 0 |

每组 LTP 覆盖 `fork01`、`waitid10`、`clock_nanosleep04`、`setitimer01` 和 `nanosleep01`，共 36 条通过断言，四组合计 144 条。首批共清理 152 次会话，其中两次网络测试由运行器额外终止并回收后台任务。两次启动结束均只剩 `init`。本批仅覆盖所列测例，完整 LTP、多核长稳和实板运行仍待验证。

在完整仓库中执行以下命令即可离线复核。第二条检查重新构建后归档的记录，两条命令都不会启动 QEMU。

```bash
python3 -B docs/contest/p0/verify.py
python3 -B docs/contest/p0/verify.py --rebuild
```

### RV64 历史整盘验收

[历史版本 7a031a6](docs/contest/review-4528038.md#L554) 在同一次启动中依次执行 glibc 和 musl 各 12 套测试。24 组均到达外层组尾，23 组起止标记完整。下表保留当时的判定，不与上面的双架构结果合并。

| 测试套件 | glibc | musl |
| --- | --- | --- |
| Basic | 32/32 | 32/32 |
| BusyBox | 55/55 | 55/55 |
| Lua | 9/9 | 9/9 |
| LTP（各 553 项） | 521 通过，26 跳过或含 TCONF，6 仅记录 | 514 通过，5 失败，28 跳过或含 TCONF，6 仅记录 |
| libctest | 185 通过，30 失败，2 超时 | 217/217 |
| UnixBench | 24 通过，3 项 SHELL 失败 | 24 通过，3 项 SHELL 失败 |
| iperf | 6/6 | 6/6 |
| Netperf | 4 项完成，TCP_CRR 超时 | 5/5 |
| cyclictest | 4/4 | 4/4 |
| libcbench | 27/27 | 27/27 |
| lmbench | 24/24 | 24/24 |
| IOzone | 8 项仅记录 | 8 项仅记录 |

glibc 的 Netperf 单独复测完成 5 项。UnixBench 在修复测试盘脚本执行权限并补齐排序输入后，两种 C 库的 6 个 SHELL 测项均产生有效样本。原盘结果保留在[串口摘录](docs/contest/evidence/applications.txt)中。

### 独立专项验收

| 模块 | 测试内容 | 归档结果 |
| --- | --- | --- |
| [文件系统与应用](docs/contest/evidence/applications.txt#L1) | RV64 运行 Git 2.49.1，初始化、提交、克隆、检出比对及两端完整性检查 | 14 步退出码均为 0 |
| [文件读取](docs/contest/review-4528038.md#L424) | 检查坏地址、文件偏移、EOF、稀疏区补零和 4 KiB 边界 | 优化前后各通过 17 项，优化版两种 C 库各通过 14 个读取相关 LTP 用例 |
| [事件通知](docs/ACCEPTANCE.md#L46) | IPv4 UDP 边沿触发、读空后再次就绪、单次触发重新启用 | 3/3 |
| [信号与转储](docs/contest/evidence/applications.txt#L186) | LoongArch64 浮点异常后核对 waitid、waitpid 和 ELF 转储 | 信号 8，等待状态 0x88，转储文件 40,960 字节 |

在仓库根目录运行 `python3 -B docs/contest/verify_evidence.py` 可核对历史归档。归档一致性检查保留原实验中的失败与超时。

## 内核设计与性能分析

### 调度与定时器 · 睡眠延迟

[每核定时器](arceos/modules/axtask/src/timers.rs)比较下一个调度节拍和最早唤醒期限，按较早者设置中断。下表从首批 [RV64](docs/contest/p0/rv.txt) 和 [LoongArch64](docs/contest/p0/la.txt) 串口提取 `nanosleep01` 的实际睡眠中位数，单位为 ms。

| 请求时间 | 每组样本数 | RV64 glibc | RV64 musl | LoongArch64 glibc | LoongArch64 musl |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 500 | 1.167 | 1.143 | 1.214 | 1.218 |
| 2 | 500 | 2.188 | 2.169 | 2.205 | 2.264 |
| 5 | 300 | 5.188 | 5.175 | 5.324 | 5.285 |
| 10 | 100 | 10.182 | 10.158 | 10.240 | 10.257 |
| 25 | 50 | 25.218 | 25.181 | 25.327 | 25.296 |
| 100 | 10 | 100.226 | 100.228 | 100.427 | 100.517 |
| 1000 | 2 | 1000.208 | 1000.192 | 1000.403 | 1000.281 |

[龙芯 musl 七档对照](docs/contest/design-report.md#L478)中，1 ms 档的中位数从 9.999 ms 降到 1.203 ms，额外等待减少 97.7%。100 ms 档只缩短 0.115 ms，收益集中在短睡眠。[子树公平调度](arceos/modules/axtask/src/cfs.rs#L312)的 CPU 份额与集中唤醒延迟尚无独立测量。

### 文件系统 · 区间读取与小文件吞吐

[EXT4 区间读取](docs/contest/evidence/integration/README.md)在 RV64 glibc 下对 12 MiB 稀疏文件读取 16 个 4 KiB 区间。每版三轮，读取与逐字节校验的虚拟耗时中位数从 **915.1801 ms 降至 10.3417 ms**，降低约 98.9%。实验使用 QEMU 8.2.2 的 `icount shift=1`，结果只反映该模拟环境的执行成本。

[内存文件小读](docs/contest/review-4528038.md#L429)比较 `e4dbb43` 与 `0efbdc4`。RV64 上运行 4 个 IOzone 进程，每进程使用 1 MiB 文件、1 KiB 记录。下表取两次独立启动的每进程最大吞吐量中位数，单位为 kB/s。

| 读操作 | glibc 优化前 → 优化后 | 变化 | musl 优化前 → 优化后 | 变化 |
| --- | ---: | ---: | ---: | ---: |
| 顺序读 | 5028.455 → 5408.245 | +7.55% | 4948.810 → 5236.930 | +5.82% |
| 随机读 | 2404.530 → 2651.005 | +10.25% | 2432.610 → 2604.000 | +7.05% |
| pread | 5355.580 → 5461.930 | +1.99% | 5332.885 → 5417.150 | +1.58% |

### 网络 · 回环吞吐量与事务速率

[首批 Netperf](docs/contest/design-report.md#L434) 每项请求运行 1 秒。流式吞吐量单位为 Mbit/s，后三列为每秒完成的事务数。TCP_CRR 每次事务都重新建立连接。

| 平台与 C 库 | UDP 发送 / 接收 | TCP 发送 | UDP_RR | TCP_RR | TCP_CRR |
| --- | ---: | ---: | ---: | ---: | ---: |
| RV64 glibc | 44.62 / 31.51 | 50.36 | 2493.57 | 2728.36 | 458.40 |
| RV64 musl | 37.44 / 31.39 | 41.99 | 2082.29 | 2307.57 | 491.28 |
| 龙芯 glibc | 50.60 / 14.94 | 60.74 | 3082.39 | 3400.73 | 551.12 |
| 龙芯 musl | 44.24 / 14.69 | 52.35 | 2739.34 | 2836.56 | 589.85 |

龙芯 glibc 的 UDP 接收速率为发送速率的 29.5%。这组回环数据只覆盖一次采样，无法据此判断物理网卡带宽或稳定的架构性能差异。

### 内存管理与管道 · 页帧回收和堆占用

[物理页管理](arceos/modules/axmm/src/cow.rs#L28)分别统计映射所有权和管道固定引用。以下 RV64 实验分别跟踪空闲页、可用内存与内核堆，三种指标不能互相替代。

| 实验 | 操作前 → 使用中 → 释放后 | 结果 |
| --- | --- | --- |
| [管道固定页，e2a7650](docs/contest/evidence/vm-wait.txt#L11) | 第 2 至 9 轮空闲页均为 253,712 → 253,648 → 253,712 | 每轮排空管道后归还 64 页。首轮另有 2,048 页净差待查 |
| [地址空间退出，5712cb1](docs/contest/evidence/vm-wait.txt#L174) | 可用内存 1,048,199,168 → 1,047,093,248 → 1,048,199,168 字节 | 可用内存恢复到初值 |
| 同一退出探针 | 堆占用 5,833 → 6,312 → 6,093 KiB | 仍高出 260 KiB，未通过 8 KiB 阈值检查 |

管道实验还在迁移后修改页面，再由父进程经 tee 和 splice 逐字节核对。9 轮共核对 4,718,592 字节，内容一致。该实验没有记录传输耗时，无法计算管道带宽。

### 进程管理与系统运行 · 会话回收与整机耗时

根据[首批](docs/contest/p0/runs.tsv)与[复跑](docs/contest/p0/rebuild/runs.tsv)的宿主起止时间，两种架构各启动两次，每次顺序执行两套 C 库的专项测试。耗时包含启动、测试与退出，时间戳精度为秒。

| 批次 | RV64 整机耗时 | LoongArch64 整机耗时 | 需额外终止后台任务的会话 | 终场进程 |
| --- | ---: | ---: | ---: | --- |
| 首批 | 45 s | 45 s | 2/152 | 仅 init |
| 重新构建后 | 45 s | 45 s | 1/152 | 仅 init |

归档可用于核对退出回收和整体运行时间。单次 fork、上下文切换、中断处理和 VirtIO 设备 I/O 暂无独立计时。

## 开发历程

| 时间 | 里程碑 | 关键提交 |
| --- | --- | --- |
| 2026 年 11 月 29 日 | 集成稀疏地址空间复制、匿名共享、零页与压缩页回读 | `9bf2827` |
| 12 月 4 日 | 完成龙芯移植，加入任务子树调度、唤醒补偿分摊与锁定映射迁移 | `099b027` · `a6f24cd` · `e2a7650` |
| 12 月 14 日 | EXT4 支持按请求区间读取和按 extent 定位，形成双架构验收基线 | `8c7db19` |
| 12 月 22 日 | 归档四组串口记录，并从新目录重新构建、复跑和核验 | `688946f` · `e7cdcb8` |

## 项目人员

| 成员 | 主要分工 |
| --- | --- |
| 陈星宇（组长） | 进程管理、任务调度与龙芯移植 |
| 方凯新 | 地址空间、物理页管理与内存回收 |
| 徐栋锋 | 文件系统、设备驱动、网络与集成验收 |

项目基于 [ArceOS](arceos/)，使用 axplat、smoltcp、[ext4-view](compat/ext4_view/)、[virtio-drivers](compat/virtio-drivers/) 和 [fatfs](compat/vendor/fatfs/) 等组件。依赖版本见 [ArceOS 锁文件](arceos/Cargo.lock)和 [runner 锁文件](compat/oscomp-runner/Cargo.lock)，各组件遵循其原有许可。

## 目录结构

以下按路径展开仓库内全部 781 个 Git 跟踪文件，包含隐藏配置、第三方依赖、测试记录和文档资源。

```text
AlvenXOS/
├── arceos/   # 内核框架
│   ├── .github/
│   │   └── workflows/
│   │       ├── build.yml
│   │       ├── docs.yml
│   │       └── test.yml
│   ├── api/
│   │   ├── arceos_api/
│   │   │   ├── src/
│   │   │   │   ├── imp/
│   │   │   │   │   ├── display.rs
│   │   │   │   │   ├── fs.rs
│   │   │   │   │   ├── mem.rs
│   │   │   │   │   ├── mod.rs
│   │   │   │   │   ├── net.rs
│   │   │   │   │   └── task.rs
│   │   │   │   ├── lib.rs
│   │   │   │   └── macros.rs
│   │   │   └── Cargo.toml
│   │   ├── arceos_posix_api/
│   │   │   ├── src/
│   │   │   │   ├── imp/
│   │   │   │   │   ├── io_mpx/
│   │   │   │   │   │   ├── epoll.rs
│   │   │   │   │   │   ├── mod.rs
│   │   │   │   │   │   └── select.rs
│   │   │   │   │   ├── pthread/
│   │   │   │   │   │   ├── mod.rs
│   │   │   │   │   │   └── mutex.rs
│   │   │   │   │   ├── fd_ops.rs
│   │   │   │   │   ├── fs.rs
│   │   │   │   │   ├── io.rs
│   │   │   │   │   ├── mod.rs
│   │   │   │   │   ├── net.rs
│   │   │   │   │   ├── pipe.rs
│   │   │   │   │   ├── resources.rs
│   │   │   │   │   ├── signal.rs
│   │   │   │   │   ├── stdio.rs
│   │   │   │   │   ├── sys.rs
│   │   │   │   │   ├── task.rs
│   │   │   │   │   └── time.rs
│   │   │   │   ├── lib.rs
│   │   │   │   └── utils.rs
│   │   │   ├── .gitignore
│   │   │   ├── Cargo.toml
│   │   │   ├── build.rs
│   │   │   └── ctypes.h
│   │   └── axfeat/
│   │       ├── src/
│   │       │   └── lib.rs
│   │       └── Cargo.toml
│   ├── configs/
│   │   ├── custom/
│   │   │   └── x86_64-pc-oslab.toml
│   │   ├── defconfig.toml
│   │   └── dummy.toml
│   ├── doc/
│   │   ├── figures/
│   │   │   ├── ArceOS.svg
│   │   │   ├── draw_jtag_connected.jpg
│   │   │   ├── image_jtag_connected.jpg
│   │   │   ├── phytium_ok.png
│   │   │   ├── phytium_select_dtb.png
│   │   │   └── phytium_uart.png
│   │   ├── README.md
│   │   ├── build.md
│   │   ├── grub_boot.md
│   │   ├── ixgbe.md
│   │   ├── jtag_debug_in_raspi4.md
│   │   ├── platform_phytium_pi.md
│   │   └── platform_raspi4.md
│   ├── examples/
│   │   ├── helloworld/
│   │   │   ├── src/
│   │   │   │   └── main.rs
│   │   │   └── Cargo.toml
│   │   ├── helloworld-c/
│   │   │   └── main.c
│   │   ├── helloworld-myplat/
│   │   │   ├── src/
│   │   │   │   └── main.rs
│   │   │   └── Cargo.toml
│   │   ├── httpclient/
│   │   │   ├── src/
│   │   │   │   └── main.rs
│   │   │   └── Cargo.toml
│   │   ├── httpclient-c/
│   │   │   ├── axbuild.mk
│   │   │   ├── features.txt
│   │   │   └── httpclient.c
│   │   ├── httpserver/
│   │   │   ├── src/
│   │   │   │   └── main.rs
│   │   │   └── Cargo.toml
│   │   ├── httpserver-c/
│   │   │   ├── axbuild.mk
│   │   │   ├── features.txt
│   │   │   └── httpserver.c
│   │   └── shell/
│   │       ├── src/
│   │       │   ├── cmd.rs
│   │       │   ├── main.rs
│   │       │   └── ramfs.rs
│   │       └── Cargo.toml
│   ├── modules/   # 内核子系统
│   │   ├── axalloc/
│   │   │   ├── src/
│   │   │   │   ├── lib.rs
│   │   │   │   └── page.rs
│   │   │   └── Cargo.toml
│   │   ├── axconfig/
│   │   │   ├── src/
│   │   │   │   └── lib.rs
│   │   │   ├── Cargo.toml
│   │   │   └── build.rs
│   │   ├── axdisplay/
│   │   │   ├── src/
│   │   │   │   └── lib.rs
│   │   │   └── Cargo.toml
│   │   ├── axdma/
│   │   │   ├── src/
│   │   │   │   ├── dma.rs
│   │   │   │   └── lib.rs
│   │   │   └── Cargo.toml
│   │   ├── axdriver/
│   │   │   ├── src/
│   │   │   │   ├── bus/
│   │   │   │   │   ├── mmio.rs
│   │   │   │   │   ├── mod.rs
│   │   │   │   │   └── pci.rs
│   │   │   │   ├── structs/
│   │   │   │   │   ├── dyn.rs
│   │   │   │   │   ├── mod.rs
│   │   │   │   │   └── static.rs
│   │   │   │   ├── drivers.rs
│   │   │   │   ├── dummy.rs
│   │   │   │   ├── ixgbe.rs
│   │   │   │   ├── lib.rs
│   │   │   │   ├── macros.rs
│   │   │   │   ├── prelude.rs
│   │   │   │   └── virtio.rs
│   │   │   ├── Cargo.toml
│   │   │   └── build.rs
│   │   ├── axfs/
│   │   │   ├── resources/
│   │   │   │   └── create_test_img.sh
│   │   │   ├── src/
│   │   │   │   ├── api/
│   │   │   │   │   ├── dir.rs
│   │   │   │   │   ├── file.rs
│   │   │   │   │   └── mod.rs
│   │   │   │   ├── fs/
│   │   │   │   │   ├── fatfs.rs
│   │   │   │   │   ├── mod.rs
│   │   │   │   │   └── myfs.rs
│   │   │   │   ├── dev.rs
│   │   │   │   ├── fops.rs
│   │   │   │   ├── lib.rs
│   │   │   │   ├── mounts.rs
│   │   │   │   └── root.rs
│   │   │   ├── tests/
│   │   │   │   ├── test_common/
│   │   │   │   │   └── mod.rs
│   │   │   │   ├── test_fatfs.rs
│   │   │   │   └── test_ramfs.rs
│   │   │   └── Cargo.toml
│   │   ├── axhal/
│   │   │   ├── src/
│   │   │   │   ├── dummy.rs
│   │   │   │   ├── irq.rs
│   │   │   │   ├── lib.rs
│   │   │   │   ├── mem.rs
│   │   │   │   ├── paging.rs
│   │   │   │   ├── percpu.rs
│   │   │   │   ├── time.rs
│   │   │   │   └── tls.rs
│   │   │   ├── .gitignore
│   │   │   ├── Cargo.toml
│   │   │   ├── build.rs
│   │   │   └── linker.lds.S
│   │   ├── axipi/
│   │   │   ├── src/
│   │   │   │   ├── event.rs
│   │   │   │   ├── lib.rs
│   │   │   │   └── queue.rs
│   │   │   └── Cargo.toml
│   │   ├── axlog/
│   │   │   ├── src/
│   │   │   │   ├── kmsg.rs
│   │   │   │   └── lib.rs
│   │   │   └── Cargo.toml
│   │   ├── axmm/
│   │   │   ├── src/
│   │   │   │   ├── backend/
│   │   │   │   │   ├── alloc.rs
│   │   │   │   │   ├── compressed.rs
│   │   │   │   │   ├── linear.rs
│   │   │   │   │   ├── mod.rs
│   │   │   │   │   ├── shared.rs
│   │   │   │   │   └── zero.rs
│   │   │   │   ├── aspace.rs
│   │   │   │   ├── cow.rs
│   │   │   │   └── lib.rs
│   │   │   └── Cargo.toml
│   │   ├── axnet/
│   │   │   ├── src/
│   │   │   │   ├── smoltcp_impl/
│   │   │   │   │   ├── addr.rs
│   │   │   │   │   ├── bench.rs
│   │   │   │   │   ├── dns.rs
│   │   │   │   │   ├── listen_table.rs
│   │   │   │   │   ├── loopback.rs
│   │   │   │   │   ├── mod.rs
│   │   │   │   │   ├── tcp.rs
│   │   │   │   │   └── udp.rs
│   │   │   │   └── lib.rs
│   │   │   └── Cargo.toml
│   │   ├── axns/
│   │   │   ├── src/
│   │   │   │   ├── lib.rs
│   │   │   │   └── link.rs
│   │   │   ├── tests/
│   │   │   │   ├── test_global.rs
│   │   │   │   └── test_thread_local.rs
│   │   │   └── Cargo.toml
│   │   ├── axruntime/
│   │   │   ├── src/
│   │   │   │   ├── lang_items.rs
│   │   │   │   ├── lib.rs
│   │   │   │   └── mp.rs
│   │   │   └── Cargo.toml
│   │   ├── axsync/
│   │   │   ├── src/
│   │   │   │   ├── lib.rs
│   │   │   │   └── mutex.rs
│   │   │   └── Cargo.toml
│   │   └── axtask/
│   │       ├── src/
│   │       │   ├── api.rs
│   │       │   ├── api_s.rs
│   │       │   ├── cfs.rs
│   │       │   ├── lib.rs
│   │       │   ├── pcb.rs
│   │       │   ├── run_queue.rs
│   │       │   ├── scheduler.rs
│   │       │   ├── signal.rs
│   │       │   ├── task.rs
│   │       │   ├── task_ext.rs
│   │       │   ├── tests.rs
│   │       │   ├── timers.rs
│   │       │   └── wait_queue.rs
│   │       └── Cargo.toml
│   ├── scripts/
│   │   ├── make/
│   │   │   ├── bsta1000b-fada.mk
│   │   │   ├── build.mk
│   │   │   ├── build_c.mk
│   │   │   ├── cargo.mk
│   │   │   ├── config.mk
│   │   │   ├── deps.mk
│   │   │   ├── features.mk
│   │   │   ├── platform.mk
│   │   │   ├── qemu.mk
│   │   │   ├── raspi4.mk
│   │   │   └── utils.mk
│   │   └── net/
│   │       ├── create-bridge.sh
│   │       ├── del-iface.sh
│   │       ├── pci-bind.sh
│   │       ├── qemu-ifup.sh
│   │       ├── set-ip-forward.sh
│   │       └── unset-ip-forward.sh
│   ├── tools/
│   │   ├── bsta1000b/
│   │   │   ├── bsta1000b-fada-arceos.its
│   │   │   └── bsta1000b-fada.dtb
│   │   ├── bwbench_client/
│   │   │   ├── src/
│   │   │   │   ├── device.rs
│   │   │   │   └── main.rs
│   │   │   ├── Cargo.toml
│   │   │   └── README.md
│   │   ├── deptool/
│   │   │   ├── src/
│   │   │   │   ├── cmd_builder.rs
│   │   │   │   ├── cmd_parser.rs
│   │   │   │   ├── d2_generator.rs
│   │   │   │   ├── lib.rs
│   │   │   │   ├── main.rs
│   │   │   │   └── mermaid_generator.rs
│   │   │   ├── Cargo.toml
│   │   │   ├── Makefile
│   │   │   └── README.md
│   │   ├── phytium_pi/
│   │   │   ├── phytium.dts
│   │   │   └── phytiumpi_firefly.dtb
│   │   ├── raspi4/
│   │   │   ├── chainloader/
│   │   │   │   ├── .vscode/
│   │   │   │   │   └── settings.json
│   │   │   │   ├── src/
│   │   │   │   │   ├── _arch/
│   │   │   │   │   │   └── aarch64/
│   │   │   │   │   │       ├── cpu/
│   │   │   │   │   │       │   ├── boot.rs
│   │   │   │   │   │       │   └── boot.s
│   │   │   │   │   │       └── cpu.rs
│   │   │   │   │   ├── bsp/
│   │   │   │   │   │   ├── device_driver/
│   │   │   │   │   │   │   ├── bcm/
│   │   │   │   │   │   │   │   ├── bcm2xxx_gpio.rs
│   │   │   │   │   │   │   │   └── bcm2xxx_pl011_uart.rs
│   │   │   │   │   │   │   ├── bcm.rs
│   │   │   │   │   │   │   └── common.rs
│   │   │   │   │   │   ├── raspberrypi/
│   │   │   │   │   │   │   ├── cpu.rs
│   │   │   │   │   │   │   ├── driver.rs
│   │   │   │   │   │   │   ├── kernel.ld
│   │   │   │   │   │   │   └── memory.rs
│   │   │   │   │   │   ├── device_driver.rs
│   │   │   │   │   │   └── raspberrypi.rs
│   │   │   │   │   ├── console/
│   │   │   │   │   │   └── null_console.rs
│   │   │   │   │   ├── cpu/
│   │   │   │   │   │   └── boot.rs
│   │   │   │   │   ├── bsp.rs
│   │   │   │   │   ├── console.rs
│   │   │   │   │   ├── cpu.rs
│   │   │   │   │   ├── driver.rs
│   │   │   │   │   ├── main.rs
│   │   │   │   │   ├── panic_wait.rs
│   │   │   │   │   ├── print.rs
│   │   │   │   │   └── synchronization.rs
│   │   │   │   ├── tests/
│   │   │   │   │   └── chainboot_test.rb
│   │   │   │   ├── .gitignore
│   │   │   │   ├── Cargo.lock
│   │   │   │   ├── Cargo.toml
│   │   │   │   ├── Makefile
│   │   │   │   ├── README.CN.md
│   │   │   │   ├── README.md
│   │   │   │   ├── build.rs
│   │   │   │   └── update.sh
│   │   │   └── common/
│   │   │       ├── serial/
│   │   │       │   ├── minipush/
│   │   │       │   │   └── progressbar_patch.rb
│   │   │       │   ├── minipush.rb
│   │   │       │   └── miniterm.rb
│   │   │       ├── docker.mk
│   │   │       ├── format.mk
│   │   │       └── operating_system.mk
│   │   └── .gitignore
│   ├── ulib/
│   │   ├── axlibc/
│   │   │   ├── c/
│   │   │   │   ├── assert.c
│   │   │   │   ├── ctype.c
│   │   │   │   ├── dirent.c
│   │   │   │   ├── dlfcn.c
│   │   │   │   ├── env.c
│   │   │   │   ├── fcntl.c
│   │   │   │   ├── flock.c
│   │   │   │   ├── fnmatch.c
│   │   │   │   ├── glob.c
│   │   │   │   ├── ioctl.c
│   │   │   │   ├── libgen.c
│   │   │   │   ├── libm.c
│   │   │   │   ├── libm.h
│   │   │   │   ├── locale.c
│   │   │   │   ├── log.c
│   │   │   │   ├── math.c
│   │   │   │   ├── mmap.c
│   │   │   │   ├── network.c
│   │   │   │   ├── poll.c
│   │   │   │   ├── pow.c
│   │   │   │   ├── printf.c
│   │   │   │   ├── printf.h
│   │   │   │   ├── printf_config.h
│   │   │   │   ├── pthread.c
│   │   │   │   ├── pwd.c
│   │   │   │   ├── resource.c
│   │   │   │   ├── sched.c
│   │   │   │   ├── select.c
│   │   │   │   ├── signal.c
│   │   │   │   ├── socket.c
│   │   │   │   ├── stat.c
│   │   │   │   ├── stdio.c
│   │   │   │   ├── stdlib.c
│   │   │   │   ├── string.c
│   │   │   │   ├── syslog.c
│   │   │   │   ├── time.c
│   │   │   │   ├── unistd.c
│   │   │   │   ├── utsname.c
│   │   │   │   └── wait.c
│   │   │   ├── include/
│   │   │   │   ├── arpa/
│   │   │   │   │   └── inet.h
│   │   │   │   ├── netinet/
│   │   │   │   │   ├── in.h
│   │   │   │   │   └── tcp.h
│   │   │   │   ├── sys/
│   │   │   │   │   ├── epoll.h
│   │   │   │   │   ├── file.h
│   │   │   │   │   ├── ioctl.h
│   │   │   │   │   ├── mman.h
│   │   │   │   │   ├── param.h
│   │   │   │   │   ├── prctl.h
│   │   │   │   │   ├── resource.h
│   │   │   │   │   ├── select.h
│   │   │   │   │   ├── socket.h
│   │   │   │   │   ├── stat.h
│   │   │   │   │   ├── time.h
│   │   │   │   │   ├── types.h
│   │   │   │   │   ├── uio.h
│   │   │   │   │   ├── un.h
│   │   │   │   │   ├── utsname.h
│   │   │   │   │   └── wait.h
│   │   │   │   ├── assert.h
│   │   │   │   ├── ctype.h
│   │   │   │   ├── dirent.h
│   │   │   │   ├── dlfcn.h
│   │   │   │   ├── endian.h
│   │   │   │   ├── errno.h
│   │   │   │   ├── fcntl.h
│   │   │   │   ├── features.h
│   │   │   │   ├── float.h
│   │   │   │   ├── fnmatch.h
│   │   │   │   ├── glob.h
│   │   │   │   ├── inttypes.h
│   │   │   │   ├── langinfo.h
│   │   │   │   ├── libgen.h
│   │   │   │   ├── limits.h
│   │   │   │   ├── locale.h
│   │   │   │   ├── math.h
│   │   │   │   ├── memory.h
│   │   │   │   ├── netdb.h
│   │   │   │   ├── poll.h
│   │   │   │   ├── pthread.h
│   │   │   │   ├── pwd.h
│   │   │   │   ├── regex.h
│   │   │   │   ├── sched.h
│   │   │   │   ├── setjmp.h
│   │   │   │   ├── signal.h
│   │   │   │   ├── stdarg.h
│   │   │   │   ├── stdbool.h
│   │   │   │   ├── stddef.h
│   │   │   │   ├── stdint.h
│   │   │   │   ├── stdio.h
│   │   │   │   ├── stdlib.h
│   │   │   │   ├── string.h
│   │   │   │   ├── strings.h
│   │   │   │   ├── syslog.h
│   │   │   │   ├── termios.h
│   │   │   │   ├── time.h
│   │   │   │   └── unistd.h
│   │   │   ├── src/
│   │   │   │   ├── errno.rs
│   │   │   │   ├── fd_ops.rs
│   │   │   │   ├── fs.rs
│   │   │   │   ├── io.rs
│   │   │   │   ├── io_mpx.rs
│   │   │   │   ├── lib.rs
│   │   │   │   ├── malloc.rs
│   │   │   │   ├── mktime.rs
│   │   │   │   ├── net.rs
│   │   │   │   ├── pipe.rs
│   │   │   │   ├── pthread.rs
│   │   │   │   ├── rand.rs
│   │   │   │   ├── resource.rs
│   │   │   │   ├── setjmp.rs
│   │   │   │   ├── signal.rs
│   │   │   │   ├── strftime.rs
│   │   │   │   ├── strtod.rs
│   │   │   │   ├── sys.rs
│   │   │   │   ├── time.rs
│   │   │   │   ├── unistd.rs
│   │   │   │   └── utils.rs
│   │   │   ├── .gitignore
│   │   │   ├── Cargo.toml
│   │   │   ├── build.rs
│   │   │   └── ctypes.h
│   │   └── axstd/
│   │       ├── src/
│   │       │   ├── fs/
│   │       │   │   ├── dir.rs
│   │       │   │   ├── file.rs
│   │       │   │   └── mod.rs
│   │       │   ├── io/
│   │       │   │   ├── mod.rs
│   │       │   │   └── stdio.rs
│   │       │   ├── net/
│   │       │   │   ├── mod.rs
│   │       │   │   ├── socket_addr.rs
│   │       │   │   ├── tcp.rs
│   │       │   │   └── udp.rs
│   │       │   ├── sync/
│   │       │   │   ├── mod.rs
│   │       │   │   └── mutex.rs
│   │       │   ├── thread/
│   │       │   │   ├── mod.rs
│   │       │   │   └── multi.rs
│   │       │   ├── env.rs
│   │       │   ├── lib.rs
│   │       │   ├── macros.rs
│   │       │   ├── os.rs
│   │       │   ├── process.rs
│   │       │   └── time.rs
│   │       └── Cargo.toml
│   ├── .clang-format
│   ├── .gitattributes
│   ├── .gitignore
│   ├── Cargo.lock
│   ├── Cargo.toml
│   ├── Dockerfile
│   ├── LICENSE.Apache2
│   ├── LICENSE.GPLv3
│   ├── LICENSE.MulanPSL2
│   ├── LICENSE.MulanPubL2
│   ├── Makefile
│   ├── README.md
│   └── rust-toolchain.toml
├── compat/   # Linux 兼容层与本地依赖
│   ├── ext4_view/
│   │   ├── src/
│   │   │   ├── iters/
│   │   │   │   ├── file_blocks/
│   │   │   │   │   ├── block_map.rs
│   │   │   │   │   └── extents_blocks.rs
│   │   │   │   ├── extents.rs
│   │   │   │   ├── file_blocks.rs
│   │   │   │   └── read_dir.rs
│   │   │   ├── journal/
│   │   │   │   ├── block_header.rs
│   │   │   │   ├── block_map.rs
│   │   │   │   ├── commit_block.rs
│   │   │   │   ├── descriptor_block.rs
│   │   │   │   ├── revocation_block.rs
│   │   │   │   └── superblock.rs
│   │   │   ├── block_cache.rs
│   │   │   ├── block_group.rs
│   │   │   ├── block_index.rs
│   │   │   ├── block_size.rs
│   │   │   ├── checksum.rs
│   │   │   ├── dir.rs
│   │   │   ├── dir_block.rs
│   │   │   ├── dir_entry.rs
│   │   │   ├── dir_entry_hash.rs
│   │   │   ├── dir_htree.rs
│   │   │   ├── error.rs
│   │   │   ├── extent.rs
│   │   │   ├── features.rs
│   │   │   ├── file.rs
│   │   │   ├── file_type.rs
│   │   │   ├── format.rs
│   │   │   ├── inode.rs
│   │   │   ├── iters.rs
│   │   │   ├── journal.rs
│   │   │   ├── label.rs
│   │   │   ├── lib.rs
│   │   │   ├── metadata.rs
│   │   │   ├── path.rs
│   │   │   ├── reader.rs
│   │   │   ├── resolve.rs
│   │   │   ├── superblock.rs
│   │   │   ├── test_util.rs
│   │   │   ├── util.rs
│   │   │   └── uuid.rs
│   │   ├── .cargo_vcs_info.json
│   │   ├── Cargo.lock
│   │   ├── Cargo.toml
│   │   ├── Cargo.toml.orig
│   │   ├── LICENSE-APACHE
│   │   ├── LICENSE-MIT
│   │   └── README.md
│   ├── oscomp-runner/
│   │   ├── docs/
│   │   │   └── dual-arch.md
│   │   ├── src/   # 用户程序装载与系统调用
│   │   │   ├── board/
│   │   │   │   ├── mod.rs
│   │   │   │   └── qemu.rs
│   │   │   ├── drivers/
│   │   │   │   ├── block_sysfs.rs
│   │   │   │   ├── blockdev.rs
│   │   │   │   ├── chardev.rs
│   │   │   │   ├── cpu_latency.rs
│   │   │   │   ├── diskstats.rs
│   │   │   │   ├── irqstat.rs
│   │   │   │   ├── loopdev.rs
│   │   │   │   ├── mod.rs
│   │   │   │   └── rtc.rs
│   │   │   ├── elf_loader/
│   │   │   │   └── lazy_reloc.rs
│   │   │   ├── syscall/
│   │   │   │   ├── loop_ioctl.rs
│   │   │   │   ├── memory_order.rs
│   │   │   │   ├── robust.rs
│   │   │   │   └── splice.rs
│   │   │   ├── trap/
│   │   │   │   ├── context.rs
│   │   │   │   ├── mod.rs
│   │   │   │   └── trap.S
│   │   │   ├── trap_la64/
│   │   │   │   ├── context.rs
│   │   │   │   ├── mod.rs
│   │   │   │   └── trap.S
│   │   │   ├── arch_contract.rs
│   │   │   ├── config.rs   # 运行器配置
│   │   │   ├── core_dump.rs
│   │   │   ├── cred.rs
│   │   │   ├── elf_loader.rs
│   │   │   ├── epoll.rs
│   │   │   ├── ext2.rs
│   │   │   ├── ext4_vfs.rs
│   │   │   ├── file_leases.rs
│   │   │   ├── ipc.rs
│   │   │   ├── irq.rs
│   │   │   ├── irq_la.rs
│   │   │   ├── main.rs   # 运行器入口
│   │   │   ├── memfs.rs
│   │   │   ├── myfs.rs
│   │   │   ├── net.rs
│   │   │   ├── plic.rs
│   │   │   ├── process.rs
│   │   │   ├── procfs.rs
│   │   │   ├── record_locks.rs
│   │   │   ├── rv64_signal.rs
│   │   │   ├── sbi.rs
│   │   │   ├── shared_file_maps.rs
│   │   │   ├── syscall.rs
│   │   │   ├── sysv_msg.rs
│   │   │   ├── sysv_sem.rs
│   │   │   ├── sysv_shm.rs
│   │   │   ├── task.rs
│   │   │   ├── test_elf_runner.rs
│   │   │   ├── test_runner.rs
│   │   │   ├── timer.rs
│   │   │   ├── trace.rs
│   │   │   ├── trap_stub.rs
│   │   │   ├── uaccess.rs
│   │   │   ├── uart_rx.rs
│   │   │   ├── unix_dgram.rs
│   │   │   └── vfat.rs
│   │   ├── Cargo.lock
│   │   ├── Cargo.toml
│   │   └── build.rs
│   ├── tools/   # 构建、运行和测试脚本
│   │   ├── probes/
│   │   │   ├── basics_ok.c
│   │   │   ├── compressed_pressure.c
│   │   │   ├── compressed_readback.c
│   │   │   ├── fork_breaks.c
│   │   │   ├── fork_fanout.c
│   │   │   ├── fs_sync.c
│   │   │   ├── lazy_elf_reloc.c
│   │   │   ├── madvise_populate.c
│   │   │   ├── memory_order.c
│   │   │   ├── min_fork.c
│   │   │   ├── mmap_boundaries.c
│   │   │   ├── mmap_populate.c
│   │   │   ├── positioned_iov.c
│   │   │   ├── shared_anon.c
│   │   │   ├── socket_vector.c
│   │   │   ├── sparse_fork.c
│   │   │   ├── sysv_shm.c
│   │   │   └── zero_page_pressure.c
│   │   ├── arch-baseline.tsv
│   │   ├── build_runner.sh
│   │   ├── check-dual-arch.sh
│   │   ├── make_suite_disk.sh
│   │   ├── probe_kernel.sh
│   │   ├── run-suite.sh
│   │   ├── run-system-qemu.sh
│   │   ├── run_probe_1g.sh
│   │   ├── rv64-suite-inventory.py
│   │   └── rv64-suite-report.py
│   ├── vendor/
│   │   ├── fatfs/
│   │   │   ├── src/
│   │   │   │   ├── boot_sector.rs
│   │   │   │   ├── dir.rs
│   │   │   │   ├── dir_entry.rs
│   │   │   │   ├── error.rs
│   │   │   │   ├── file.rs
│   │   │   │   ├── fs.rs
│   │   │   │   ├── io.rs
│   │   │   │   ├── lib.rs
│   │   │   │   ├── log_macros.rs
│   │   │   │   ├── table.rs
│   │   │   │   └── time.rs
│   │   │   ├── Cargo.toml
│   │   │   ├── LICENSE.txt
│   │   │   └── README.md
│   │   ├── glibc-locale/
│   │   │   ├── C.utf8/
│   │   │   │   ├── LC_MESSAGES/
│   │   │   │   │   └── SYS_LC_MESSAGES
│   │   │   │   ├── LC_ADDRESS
│   │   │   │   ├── LC_COLLATE
│   │   │   │   ├── LC_CTYPE
│   │   │   │   ├── LC_IDENTIFICATION
│   │   │   │   ├── LC_MEASUREMENT
│   │   │   │   ├── LC_MONETARY
│   │   │   │   ├── LC_NAME
│   │   │   │   ├── LC_NUMERIC
│   │   │   │   ├── LC_PAPER
│   │   │   │   ├── LC_TELEPHONE
│   │   │   │   └── LC_TIME
│   │   │   ├── COPYING.LIB
│   │   │   ├── COPYRIGHT
│   │   │   └── README.md
│   │   ├── libgcc/
│   │   │   ├── COPYING.RUNTIME
│   │   │   ├── COPYING3
│   │   │   ├── README.md
│   │   │   └── prepare-riscv64.sh
│   │   └── musl/
│   │       ├── README.md
│   │       ├── build-riscv64.sh
│   │       ├── musl-1.2.5.tar.gz
│   │       └── scheduler-abi.patch
│   └── virtio-drivers/
│       ├── .github/
│       │   └── workflows/
│       │       └── main.yml
│       ├── src/
│       │   ├── device/
│       │   │   ├── net/
│       │   │   │   ├── dev.rs
│       │   │   │   ├── dev_raw.rs
│       │   │   │   ├── mod.rs
│       │   │   │   └── net_buf.rs
│       │   │   ├── socket/
│       │   │   │   ├── connectionmanager.rs
│       │   │   │   ├── error.rs
│       │   │   │   ├── mod.rs
│       │   │   │   ├── protocol.rs
│       │   │   │   └── vsock.rs
│       │   │   ├── sound/
│       │   │   │   └── fake.rs
│       │   │   ├── blk.rs
│       │   │   ├── common.rs
│       │   │   ├── console.rs
│       │   │   ├── gpu.rs
│       │   │   ├── input.rs
│       │   │   ├── mod.rs
│       │   │   └── sound.rs
│       │   ├── hal/
│       │   │   └── fake.rs
│       │   ├── queue/
│       │   │   └── owning.rs
│       │   ├── transport/
│       │   │   ├── pci/
│       │   │   │   └── bus.rs
│       │   │   ├── fake.rs
│       │   │   ├── mmio.rs
│       │   │   ├── mod.rs
│       │   │   └── pci.rs
│       │   ├── hal.rs
│       │   ├── lib.rs
│       │   ├── queue.rs
│       │   └── volatile.rs
│       ├── .cargo-ok
│       ├── .cargo_vcs_info.json
│       ├── .gitignore
│       ├── Cargo.toml
│       ├── Cargo.toml.orig
│       ├── LICENSE
│       ├── README.md
│       └── rust-toolchain.toml
├── docs/
│   ├── contest/   # 报告、答辩稿与实测记录
│   │   ├── assets/
│   │   │   ├── AlvenXOS-Design-preview.png
│   │   │   ├── AlvenXOS-experiments.png
│   │   │   ├── AlvenXOS-icon.png
│   │   │   ├── AlvenXOS-icon.svg
│   │   │   └── hdu.png
│   │   ├── evidence/
│   │   │   ├── integration/
│   │   │   │   ├── README.md
│   │   │   │   ├── baseline-1.txt
│   │   │   │   ├── candidate-1.txt
│   │   │   │   ├── candidate-2.txt
│   │   │   │   ├── ext4-1.txt
│   │   │   │   ├── ext4-2.txt
│   │   │   │   ├── kernel-update.patch
│   │   │   │   ├── network-update.patch
│   │   │   │   ├── perf.c
│   │   │   │   ├── pread-after-1.txt
│   │   │   │   ├── pread-after-2.txt
│   │   │   │   ├── pread-after-3.txt
│   │   │   │   ├── pread-before-1.txt
│   │   │   │   ├── pread-before-2.txt
│   │   │   │   ├── pread-before-3.txt
│   │   │   │   ├── pread-unwritten.txt
│   │   │   │   └── runs.json
│   │   │   ├── mm-retire/
│   │   │   │   ├── helper.c
│   │   │   │   ├── probe.c
│   │   │   │   ├── raw.h
│   │   │   │   └── strict.patch
│   │   │   ├── applications.txt
│   │   │   ├── excerpts.tsv
│   │   │   ├── io-baseline-1.txt
│   │   │   ├── io-baseline-2.txt
│   │   │   ├── io-candidate-1.txt
│   │   │   ├── io-candidate-2.txt
│   │   │   ├── la-basic.txt
│   │   │   ├── la-first.txt
│   │   │   ├── la-ltp.txt
│   │   │   ├── la-net-musl.txt
│   │   │   ├── la-net.txt
│   │   │   ├── la-period.txt
│   │   │   ├── la-rearm.txt
│   │   │   ├── la-rebuilt-2.txt
│   │   │   ├── la-rebuilt-3.txt
│   │   │   ├── la-rebuilt.txt
│   │   │   ├── runs.tsv
│   │   │   ├── rv-basic.txt
│   │   │   ├── rv-ltp-net.txt
│   │   │   ├── rv-period.txt
│   │   │   ├── timer-stop.txt
│   │   │   └── vm-wait.txt
│   │   ├── figures/
│   │   │   ├── 01.svg
│   │   │   ├── 02.svg
│   │   │   ├── 03.svg
│   │   │   ├── 04.svg
│   │   │   ├── 05.svg
│   │   │   ├── 06.svg
│   │   │   ├── 07.svg
│   │   │   ├── 08.svg
│   │   │   ├── 09.svg
│   │   │   ├── 10.svg
│   │   │   ├── 11.svg
│   │   │   ├── 12.svg
│   │   │   ├── README.md
│   │   │   ├── architecture.png
│   │   │   ├── core.png
│   │   │   ├── cow.png
│   │   │   ├── deadlines.png
│   │   │   ├── fd.png
│   │   │   ├── git-io.png
│   │   │   ├── iozone.png
│   │   │   ├── late-irq.png
│   │   │   ├── lifetime.png
│   │   │   ├── pinned.png
│   │   │   ├── pipe.png
│   │   │   ├── sleep-overrun.png
│   │   │   ├── traps.png
│   │   │   └── wakeup.png
│   │   ├── history/
│   │   │   └── design-report-4528038.pdf
│   │   ├── p0/
│   │   │   ├── la/
│   │   │   │   ├── build.exit
│   │   │   │   ├── compiled-env.txt
│   │   │   │   ├── context.txt
│   │   │   │   ├── host-status.txt
│   │   │   │   ├── input.sha256
│   │   │   │   ├── output.sha256
│   │   │   │   ├── qemu-effective-argv.txt
│   │   │   │   └── serial.log
│   │   │   ├── rebuild/
│   │   │   │   ├── la/
│   │   │   │   │   ├── build.exit
│   │   │   │   │   ├── compiled-env.txt
│   │   │   │   │   ├── context.txt
│   │   │   │   │   ├── host-status.txt
│   │   │   │   │   ├── input.sha256
│   │   │   │   │   ├── output.sha256
│   │   │   │   │   ├── qemu-effective-argv.txt
│   │   │   │   │   └── serial.log
│   │   │   │   ├── rv/
│   │   │   │   │   ├── build.exit
│   │   │   │   │   ├── compiled-env.txt
│   │   │   │   │   ├── context.txt
│   │   │   │   │   ├── host-status.txt
│   │   │   │   │   ├── input.sha256
│   │   │   │   │   ├── output.sha256
│   │   │   │   │   ├── qemu-effective-argv.txt
│   │   │   │   │   └── serial.log
│   │   │   │   ├── defaults.sha256
│   │   │   │   └── runs.tsv
│   │   │   ├── rv/
│   │   │   │   ├── build.exit
│   │   │   │   ├── compiled-env.txt
│   │   │   │   ├── context.txt
│   │   │   │   ├── host-status.txt
│   │   │   │   ├── input.sha256
│   │   │   │   ├── output.sha256
│   │   │   │   ├── qemu-effective-argv.txt
│   │   │   │   └── serial.log
│   │   │   ├── .gitattributes
│   │   │   ├── README.md
│   │   │   ├── defaults.sha256
│   │   │   ├── la.txt
│   │   │   ├── reproduce.sh
│   │   │   ├── runs.tsv
│   │   │   ├── rv.txt
│   │   │   └── verify.py
│   │   ├── report/
│   │   │   ├── README.md
│   │   │   ├── build.py
│   │   │   ├── contents.json
│   │   │   ├── pages.json
│   │   │   └── vector_figures.py
│   │   ├── .gitattributes
│   │   ├── AlvenXOS-evidence.zip
│   │   ├── README.md
│   │   ├── SHA256SUMS
│   │   ├── appendix.md
│   │   ├── build_report.py
│   │   ├── compose_media.py
│   │   ├── defense.pdf
│   │   ├── defense.pptx
│   │   ├── design-brief.pdf
│   │   ├── design-report.md
│   │   ├── design-report.pdf
│   │   ├── draw_figures.py
│   │   ├── review-4528038.md
│   │   ├── test_verifier.py
│   │   └── verify_evidence.py
│   ├── ACCEPTANCE.md
│   ├── kernel-internals.docx
│   └── kernel-internals.md
├── platconfig/   # 平台配置
│   ├── loongarch64-qemu-virt.toml
│   └── riscv64-qemu-virt.toml
├── tools/   # 项目工具
│   ├── Dockerfile
│   ├── gen_kernel_doc.py
│   └── md_to_docx.py
├── .axconfig-loongarch64.toml
├── .axconfig-riscv64.toml
├── .dockerignore
├── .gitattributes
├── .gitignore
├── Makefile   # 构建入口
├── QUICK_START.md
├── README.md
├── combine_la.py
├── patch_elf.py
├── patch_elf_la.py
├── rust-toolchain.toml
├── trampoline.S
├── trampoline.ld
└── trampoline_to_0x80000000.S
```
