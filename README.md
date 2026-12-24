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

只想核对已发布的结果，可直接跳到[验收结果](#验收结果)。要启动内核，请在 Linux 或 WSL2 中克隆本仓库，在仓库根目录完成构建，再为目标架构准备测试盘副本。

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

[实测版本 8c7db19](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/8c7db1957dd056c141322cb84e442fb6de1c8753) 按架构各冷启动一次，依次运行 glibc 和 musl 程序。点击组合名称可查看原始串口记录。

| 架构与 C 库 | Basic 程序 | 定向 LTP 用例 | Netperf 有效测项 | 清理后残留任务 |
| --- | ---: | ---: | ---: | ---: |
| [RV64 · glibc](docs/contest/p0/rv.txt#L161) | 32/32 | 5/5 | 5/5 | 0 |
| [RV64 · musl](docs/contest/p0/rv.txt#L706) | 32/32 | 5/5 | 5/5 | 0 |
| [LoongArch64 · glibc](docs/contest/p0/la.txt#L95) | 32/32 | 5/5 | 5/5 | 0 |
| [LoongArch64 · musl](docs/contest/p0/la.txt#L648) | 32/32 | 5/5 | 5/5 | 0 |

首批共清理 152 次会话，其中两次网络测试由运行器额外终止并回收后台任务。两次启动结束均只剩 `init`。本批仅覆盖所列测例，完整 LTP、多核长稳和实板运行仍待验证。

在完整仓库中执行以下命令即可离线复核。第二条检查重新构建后归档的记录，两条命令都不会启动 QEMU。

```bash
python3 -B docs/contest/p0/verify.py
python3 -B docs/contest/p0/verify.py --rebuild
```

## 内核设计与性能分析方法

### 大量子任务同时唤醒时，如何分配 CPU？

[调度器](arceos/modules/axtask/src/cfs.rs#L312)把每棵活跃子树作为一个实体放入父级队列，执行时间沿祖先路径累计。阻塞任务唤醒时，每层按同级实体数分摊一个节拍的虚拟时间补偿上限。计数包含仍在睡眠的同级实体，避免先醒来的任务独占补偿。调度树深度上限为 8。

要检验这一策略，可固定单核、相同 nice 值和测量时长，让一个分支持续计算，另一个分支逐步增加子任务数量。分别比较持续运行和集中唤醒时的分支 CPU 份额、P99 等待时间与总吞吐量。该专项尚无归档结果。

### 已有实验如何测量？

以下实验使用各自的版本和环境。复测时应固定内核配置、镜像与 QEMU 参数，先校验输出，再比较耗时或资源占用。

| 问题 | 测量方法 | 已归档结果 |
| --- | --- | --- |
| [短睡眠是否多等一个节拍](arceos/modules/axtask/src/timers.rs) | LoongArch64 / musl 对比固定节拍与按最近期限设置定时器。运行七档 nanosleep，1 ms 档每版采样 500 次。 | 1 ms 档中位数由 9.999 ms 降至 1.203 ms，通过档数由 2/7 增至 7/7。 |
| [EXT4 小读是否需要读取整个文件](docs/contest/evidence/integration/README.md) | RV64 / glibc 在 12 MiB 稀疏文件上读取 16 个 4 KiB 区间，取三轮虚拟耗时中位数。 | 915.1801 ms 降至 10.3417 ms。使用 QEMU 8.2.2 的 `icount shift=1`，不能推算实体磁盘速度。 |
| [迁移映射后管道能否读到修改](docs/contest/evidence/vm-wait.txt#L11) | RV64 将 64 页分入 8 条管道，迁移后修改内容并退出写端。父进程通过 tee 和 splice 两条路径逐字节比较。 | 9 轮共 4,718,592 字节一致。首轮空闲页净差 2,048 页，原因待查。 |

[页面引用管理](arceos/modules/axmm/src/cow.rs#L28)分别记录映射所有权和管道固定引用。前者参与写时复制判断，两类引用都归零才能回收物理帧。评估[匿名页压缩](arceos/modules/axmm/src/backend/compressed.rs)时还要统计内核堆占用，历史探针多占 260 KiB，未通过 8 KiB 阈值检查。详见[实验索引](docs/contest/README.md)。

## 目录结构

```text
AlvenXOS/
├── Makefile                     双架构构建与运行入口
├── rust-toolchain.toml          Rust 工具链配置
├── platconfig/                  两种 virt 平台的内存与设备布局
├── arceos/modules/              axhal、axtask、axmm、axfs、axnet、axdriver
├── compat/
│   ├── oscomp-runner/src/
│   │   ├── main.rs              运行器入口与初始化
│   │   ├── config.rs            运行器配置
│   │   ├── trap/、trap_la64/    RV64 与 LoongArch64 陷入处理
│   │   ├── elf_loader.rs        ELF 装载与初始用户栈
│   │   ├── syscall.rs           Linux 系统调用分派
│   │   ├── process.rs、task.rs  进程资源与任务状态
│   │   ├── ext4_vfs.rs          EXT4 读取与文件对象
│   │   ├── memfs.rs             内存文件与挂载管理
│   │   └── net.rs               套接字与网络操作
│   ├── ext4_view/               EXT4 读取依赖
│   ├── virtio-drivers/          VirtIO 驱动依赖
│   ├── vendor/                  文件系统与用户态运行库依赖
│   └── tools/                   构建、QEMU 启动和专项探针
├── docs/contest/                报告、答辩稿、实验记录与复核脚本
└── tools/                       文档与构建工具
```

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
