<p align="center"><img src="docs/contest/assets/hdu.png" alt="杭州电子科技大学" width="1200"></p>

# AlvenXOS

<img src="docs/contest/assets/AlvenXOS-icon.png" alt="AlvenXOS" width="76" align="right">

AlvenXOS 是杭州电子科技大学团队基于 Rust 和 ArceOS 开发的双架构操作系统内核。它在 RISC-V 64 和 LoongArch64 上运行面向各自架构编译的 Linux 用户程序，共用一套进程、内存、文件和网络接口。

## 项目文档

- [AlvenXOS 操作系统内核设计报告（PDF）](docs/contest/design-report.pdf)
- [AlvenXOS 双架构操作系统内核答辩稿（PPTX）](docs/contest/defense.pptx)
- [AlvenXOS 内核演示视频（MP4）](docs/contest/demo.mp4)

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

[验收结果](#验收结果) · [模块性能](#内核设计与性能分析) · [开发历程](#开发历程) · [项目人员](#项目人员) · [目录结构](#目录结构) · [参考项目](#参考项目) · [许可证](#许可证)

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

默认内核与专项验收内核启用的测例不同。复现 Basic、定向 LTP 和 Netperf 请按[整机复现说明](docs/contest/p0/README.md)准备镜像并运行专项脚本。`make suite` 使用宿主机的用户态 QEMU，无法验证本内核的启动过程。

## 验收结果

### RV64 历史整盘验收

[历史版本 7a031a6](docs/contest/review-4528038.md#L554) 在同一次启动中依次执行 glibc 和 musl 各 12 套测试。24 组均到达外层组尾，23 组起止标记完整。下表保留当时的判定。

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

### LoongArch64（龙芯）历史验收

龙芯的移植记录和后续实测采用不同的用例范围。仓库尚无按 RV64 十二套格式拆分的龙芯整盘清单，以下按批次列出可核对的结果。

| 阶段 | 测试范围 | 结果 |
| --- | --- | --- |
| [早期移植记录](compat/oscomp-runner/docs/dual-arch.md#L289) | 文档所列全量运行，未按 C 库和套件拆分 | 80 项通过、34 项失败，失败原因未逐项分类 |
| [基础程序](docs/contest/evidence/la-basic.txt) | `ec337ec`，glibc 与 musl | 各 32/32 |
| [定向 LTP](docs/contest/evidence/la-ltp.txt) | fork01、waitid10、clock_nanosleep04、setitimer01、nanosleep01 | 两种 C 库各 5/5，独立复建后[三次冷启动](docs/contest/review-4528038.md#L11)均通过 |
| [网络初测](docs/contest/design-report.md#L409) | `ec337ec`，UDP_STREAM | glibc 和 musl 分别在 260 秒、150 秒后超时 |
| [网络修复联调](docs/contest/evidence/integration/README.md#L18) | `0adefbc` 与 `8c7db19` 各运行两轮 | 每轮两种 C 库合计 Basic 64/64、Netperf 10/10，终场仅剩 init |
| [专项验收](docs/contest/p0/la.txt)与[重新构建后复跑](docs/contest/p0/rebuild/la/serial.log) | `8c7db19`，QEMU 10.0.2，单核、1 GiB | 两轮中 glibc、musl 各完成 Basic 32/32、定向 LTP 5/5、Netperf 5/5 |

### 独立专项验收

| 模块 | 测试内容 | 归档结果 |
| --- | --- | --- |
| [文件系统与应用](docs/contest/evidence/applications.txt#L1) | RV64 运行 Git 2.49.1，初始化、提交、克隆、检出比对及两端完整性检查 | 14 步退出码均为 0 |
| [文件读取](docs/contest/review-4528038.md#L424) | 检查坏地址、文件偏移、EOF、稀疏区补零和 4 KiB 边界 | 优化前后各通过 17 项，优化版两种 C 库各通过 14 个读取相关 LTP 用例 |
| [事件通知](docs/ACCEPTANCE.md#L46) | IPv4 UDP 边沿触发、读空后再次就绪、单次触发重新启用 | 3/3 |
| [信号与转储](docs/contest/evidence/applications.txt#L186) | LoongArch64 浮点异常后核对 waitid、waitpid 和 ELF 转储 | 信号 8，等待状态 0x88，转储文件 40,960 字节 |

在仓库根目录运行以下命令可离线核对归档。脚本检查记录一致性，保留原实验中的失败与超时。

```bash
python3 -B docs/contest/verify_evidence.py
python3 -B docs/contest/p0/verify.py
python3 -B docs/contest/p0/verify.py --rebuild
```

## 内核设计与性能分析

### 调度与定时器 · 睡眠延迟

[每核定时器](arceos/modules/axtask/src/timers.rs)比较下一个调度节拍和最早唤醒期限，按较早者设置中断。下表从 `8c7db19` 首批 [RV64](docs/contest/p0/rv.txt) 和 [LoongArch64](docs/contest/p0/la.txt) 串口提取 `nanosleep01` 的实际睡眠中位数，单位为 ms。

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

[![AlvenXOS 从多进程运行时到双架构复测的开发时间线](docs/contest/assets/timeline.svg)](docs/contest/assets/timeline.svg)

<details>
<summary>查看各阶段的 Git 提交（按提交日期排列）</summary>

| 2026 年 | 阶段 | 关键提交 |
| --- | --- | --- |
| 11.24 | 多进程运行时 | `32cff5e` |
| 11.29 | 设备与内存 | `397a903` · `9bf2827` |
| 11.30 | RV64 集成 | `9d95cc0` |
| 12.02 | 进程间通信 | `5998f0a` · `f11fbaa` |
| 12.03 | 进程与文件描述符 | `4415ab1` · `18f6fb2` |
| 12.04 | 双架构移植 | `099b027` · `a6f24cd` · `e2a7650` |
| 12.10 | RV64 每核计时 | `6b7fa0e` |
| 12.16 | 龙芯定时与转储 | `5be8c3c` · `ec337ec` |
| 12.21 | 网络与磁盘读取 | `cea6115` · `0adefbc` · `8c7db19` |
| 12.22 | 构建与复测 | `688946f` · `e7cdcb8` |
| 12.23 | 设计资料发布 | `f8c46a5` · `3ff170b` |

</details>

## 项目人员

| 成员 | 主要分工 |
| --- | --- |
| 陈星宇（组长） | 进程管理、任务调度与龙芯移植 |
| 方凯新 | 地址空间、物理页管理与内存回收 |
| 徐栋锋 | 文件系统、设备驱动、网络与集成验收 |

## 目录结构

```text
AlvenXOS/                         # 双架构内核项目
├── Makefile                      # 内核构建与 QEMU 运行入口
├── rust-toolchain.toml           # Rust 工具链版本与编译目标
├── platconfig/                   # RV64 与龙芯平台的内存和设备配置
├── arceos/                       # 内核框架
│   └── modules/                  # 内核核心模块
│       ├── axhal/                # 硬件抽象与平台接口
│       ├── axtask/               # 任务调度与定时器
│       ├── axmm/                 # 地址空间、缺页与写时复制
│       ├── axfs/                 # 文件系统抽象
│       ├── axnet/                # 网络协议栈接口
│       └── axdriver/             # 设备驱动管理
├── compat/                       # Linux 兼容层及依赖
│   ├── oscomp-runner/src/        # 用户程序运行环境
│   │   ├── main.rs               # 运行器入口与初始化
│   │   ├── elf_loader.rs         # ELF 装载与用户栈初始化
│   │   ├── syscall.rs            # Linux 系统调用分派
│   │   ├── process.rs            # 进程创建、等待与退出
│   │   ├── trap/                 # RV64 陷入处理
│   │   └── trap_la64/            # LoongArch64 陷入处理
│   ├── ext4_view/                # EXT4 文件读取
│   ├── virtio-drivers/           # VirtIO 设备驱动
│   └── tools/                    # 镜像制作、QEMU 启动与测试探针
├── docs/contest/                 # 设计报告、答辩稿与实验记录
└── tools/                        # 构建环境与文档工具
```

## 参考项目

### 内核框架与组件

| 项目 | 在 AlvenXOS 中的用途 |
| --- | --- |
| [ArceOS](https://github.com/arceos-org/arceos) 与 [axplat](https://github.com/arceos-org/axplat_crates) | 提供平台启动、硬件抽象、任务调度和地址空间管理框架。团队在此基础上扩展了每核定时唤醒与页面管理。 |
| [ext4-view](https://github.com/nicholasbishop/ext4-view-rs) | 读取只读 EXT4 根盘。仓内版本扩展了元数据访问与文件区段定位。 |
| [rsext4](https://github.com/Starry-OS/rsext4) 与 [rust-fatfs](https://github.com/rafalh/rust-fatfs) | 分别用于 EXT2 和 VFAT 文件系统后端。 |
| [virtio-drivers](https://github.com/rcore-os/virtio-drivers) 与 [smoltcp](https://github.com/smoltcp-rs/smoltcp) | 提供 VirtIO 设备驱动及 TCP/IP 协议栈。 |

### 设计报告参考

团队撰写设计报告时参考了以下项目的公开文档。具体章节和页码见[实测附录第 8.4 节](docs/contest/appendix.md#L81)。

- **架构与执行路径**　[Kairix](https://gitlab.eduxiji.net/educg-group-48535-3229427/T2026181239910993-776/-/blob/fbe3ce550e622265babd347996f92b8abc9dc2fa/Unicus%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf)、[HITOS](https://gitlab.eduxiji.net/educg-group-48535-3229427/T2026102139911088-2581/-/blob/284aab00884a779a5d693817c24b62a0d76f8e7b/HITOS%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf)、[RocketOS](https://gitlab.eduxiji.net/T202510213995926/oskernel2025-rocketos/-/blob/f8b51fbbf7ea1242391a3bfecc22e7bc47121a9d/docs/RocketOS%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf)
- **文件系统与组件分工**　[KernelX](https://gitlab.eduxiji.net/educg-group-48535-3229427/T2026103369910030-2889/-/blob/12ac84b6401cbddf75ca937ad485f8437cb3dc1d/%E8%AE%BE%E8%AE%A1%E6%96%87%E6%A1%A3.pdf)、[Starry Mix](https://github.com/chyyuu/starry-mix/blob/main/%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf)
- **应用验证、等待行为与时钟实验**　[NoAxiom](https://github.com/NoAxiom/NoAxiom-OS/blob/main/docs/final.pdf)、[NighthawkOS](https://gitlab.eduxiji.net/T202518123995755/oskernel2025-nighthawkos/-/blob/main/NighthawkOS%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf)、[OSOSOS](https://gitlab.eduxiji.net/T2026104869910278/oskernel2026-ososos/-/blob/main/docs/%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf)

## 许可证

AlvenXOS 尚未声明覆盖整个仓库的统一许可证。下表列出主要上游组件各自声明的许可，适用范围见[设计报告第 63 页](docs/contest/design-report.pdf#page=63)和[组件来源清单](docs/contest/review-4528038.md#L868)。

| 组件 | 许可证 |
| --- | --- |
| ArceOS、axplat | [GPL-3.0-or-later](arceos/LICENSE.GPLv3) 或 [Apache-2.0](arceos/LICENSE.Apache2) 或 [MulanPSL-2.0](arceos/LICENSE.MulanPSL2) |
| ext4-view 0.9.3 | [MIT](compat/ext4_view/LICENSE-MIT) 或 [Apache-2.0](compat/ext4_view/LICENSE-APACHE) |
| rsext4 0.9.2、rust-fatfs 0.4.0 | 分别为 Apache-2.0 和 [MIT](compat/vendor/fatfs/LICENSE.txt) |
| virtio-drivers 0.13.0、smoltcp 0.12.0 | 分别为 MIT 和 0BSD |

运行库与区域数据的版权及许可说明见 [musl](compat/vendor/musl/README.md)、[glibc locale](compat/vendor/glibc-locale/COPYRIGHT) 和 [libgcc 运行库例外](compat/vendor/libgcc/COPYING.RUNTIME)。报告、答辩稿和演示视频的授权范围由团队另行确认。
