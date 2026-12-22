# AlvenXOS
## [在线查看华东区域赛设计文档（PDF，50 页）](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/main/docs/contest/design-report.pdf)
[设计正文](docs/contest/design-report.md) · [实测附录](docs/contest/appendix.md) · [运行验收](docs/ACCEPTANCE.md) · [运行清单](docs/contest/evidence/runs.tsv)

报告末尾的[联调记录](docs/contest/design-report.md#12-月-21-日联调记录)说明了候选版 `8c7db19` 的两项改动。龙芯网络测试可以跑完，RV64 读取文件里的一小段时也省掉了重复读取。原报告正文使用主线 `ec337ec` 的实验记录。[候选补丁与复现](docs/contest/evidence/integration/README.md)

AlvenXOS 是面向操作系统设计赛的内核。仓库内的 ArceOS 提供平台初始化、页表、调度与 VirtIO 支撑，`compat/oscomp-runner` 实现 Linux ABI 适配、用户 ELF、进程及 I/O。现有双架构启动和基础验收使用 QEMU `virt` 上的 RV64 和 LoongArch64，每种架构使用 1 hart、1 GiB。

**阅读与复现**　第 1 章用转储状态和短睡眠演示内核行为，第 6 章给出复现步骤。工程、构建环境与开发历史见[附录第 8.1 节](docs/contest/appendix.md)。本提交已包含[完整文档](docs/contest/)。文中所称的“文档分支”是成稿时的来源，可直接在本页阅读和复核。复现实验请使用[内核基线 `ec337ec`](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/ec337ec65654613f74b878e4ce6de443497b25e6)，PDF 内的链接指向生成该版的正文与程序。

**离线复核**　在完整仓库根目录执行 `python3 -B docs/contest/verify_evidence.py`，无需镜像或模拟器。预期看到七批通过和三次已知超时，最后打印 `Archive consistent`。这表示归档记录一致。各批次串口见[实测证据目录](docs/contest/evidence/)。

## 从启动到用户态

RV64 通过 OpenSBI 进入内核。LoongArch64 使用 RAM 跳板进入内核。ArceOS 初始化内存、设备和调度后，runner 经 VirtIO 块设备读取 EXT4，并通过 ELF 装载器准备地址空间、用户栈与陷入上下文。RV64 的 `ecall` 和 LoongArch64 的 `syscall` 进入各自的陷入入口，再交给 Linux 系统调用分派。

| 路径 | 实现边界 |
| --- | --- |
| [ELF 装载](compat/oscomp-runner/src/elf_loader.rs)、[trap](compat/oscomp-runner/src/trap/)、[系统调用](compat/oscomp-runner/src/syscall.rs) | ELF 映射和初始栈，用户与内核现场的保存和恢复，Linux 调用号、架构相关参数、用户地址拷贝及 errno。 |
| [地址空间](arceos/modules/axmm/src/aspace.rs)、[进程](compat/oscomp-runner/src/process.rs)、[任务](compat/oscomp-runner/src/task.rs) | `fork/clone` 分别处理独立与共享地址空间，私有映射由缺页路径处理写时复制。任务退出进入 `on_process_exit` 发布等待状态。退出时交还 FD 表、共享表最后持有者释放和父进程先读到管道 EOF 再 `wait4` 属于候选验收条件。 |
| [块盘入口](compat/oscomp-runner/src/myfs.rs)、[EXT4 VFS](compat/oscomp-runner/src/ext4_vfs.rs)、[内存文件](compat/oscomp-runner/src/memfs.rs) | 只读 EXT4 根盘与挂载点、可写内存文件、`/proc` 和设备节点。描述符读写经打开对象分派到文件、管道、设备或套接字。 |
| [设备模块](compat/oscomp-runner/src/drivers/)、[IRQ](compat/oscomp-runner/src/irq.rs)、[PLIC](compat/oscomp-runner/src/plic.rs) | 跟随平台注册块设备和网卡。串口接收中断进入字符设备队列，控制台输出经 HAL。 |
| [网络 ABI](compat/oscomp-runner/src/net.rs)、[axnet](arceos/modules/axnet/) | `axnet` 与 smoltcp 提供协议栈，runner 提供 IPv4 TCP/UDP socket、绑定、连接、监听、收发与就绪通知的 Linux 接口。 |

AlbertXXuu 负责 VFS、设备驱动与网络。进程、龙芯适配及内存分工与待核事项见[设计文档第 7 章](docs/contest/design-report.md)。

## 仓库入口与构建

| 路径 | 内容 |
| --- | --- |
| [Makefile](Makefile)、[平台配置](platconfig/)、[Rust 工具链](rust-toolchain.toml) | 根目录是构建入口。平台配置定义 RV64 和 LoongArch64 的内存、CPU 和设备布局。 |
| [ArceOS](arceos/)、[EXT4 读取](compat/ext4_view/)、[VirtIO 支撑](compat/virtio-drivers/)、[FAT 文件系统](compat/vendor/fatfs/) | 仓库内的平台、调度、内存和驱动代码，以及 Cargo 使用的本地依赖。外部 Rust 依赖的版本记录在 `arceos/Cargo.lock` 与 `compat/oscomp-runner/Cargo.lock`。 |
| [runner](compat/oscomp-runner/)、[工具](compat/tools/)、[C 探针](compat/tools/probes/) | 用户态装载和测例入口、构建与 QEMU 包装、内存和进程专项探针。 |

Linux 或 WSL 需 Git、GNU Make、GNU tar、Python 3.10 及以上、Rustup、Bash 与 binutils。RV64 另需 Linux 交叉 GCC 和同前缀的 `objcopy`。请先按[正文 6.2 节](docs/contest/design-report.md)核对交叉工具及 glibc 的 `libgcc_s.so.1`。根 Makefile 使用固定的 Rust `nightly-2025-05-20`，并关闭 Rustup 自动安装。第一次构建时，从仓库根目录联网准备工具链和锁定的依赖。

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

`make` 和 `make all` 都在根目录生成 `kernel-rv` 和 `kernel-la`。单架构构建使用 `make kernel-rv` 或 `make kernel-la`。依赖缓存齐全后可以设置 `CARGO_NET_OFFLINE=true`。整机启动依赖相应架构的 QEMU 和测试盘。

```bash
FS_IMG=/path/to/sdcard-rv.img MEM=1G SMP=1 make run-system arch=riscv64
FS_IMG=/path/to/sdcard-la.img MEM=1G SMP=1 make run-system arch=loongarch64
```

未设置 `FS_IMG` 时使用根目录对应架构的 `sdcard-rv.img` 或 `sdcard-la.img`。`AUX_IMG` 指定可选附加盘，缺省分别检查 `disk.img` 和 `disk-la-extra.img`。RV64 使用 VirtIO MMIO，LoongArch64 使用 VirtIO PCI。专项 C 探针可独立编成静态 RV64 ELF，再放入测试镜像副本。现有 `compat/tools/run_probe_1g.sh` 会改写所指定镜像的 `/glibc/basic/brk`，只对专用副本使用。

LoongArch64 的 QEMU 入口按 QEMU 10.0.2 virt 与 1 GiB 内存验证。`make kernel-la` 将跳板放在内核已加载段之后的 RAM，避免和 QEMU 固件闪存冲突。

整机验收使用上面的 `run-system` 入口，并读取串口中的来宾结果。`make suite` 和 `make suite-all` 通过宿主机的用户态 QEMU 运行外部测例。它们以及本地测例盘的构建需要另备根目录下的 `testsuits-for-oskernel/` 源码树。固定测试盘保存在仓库外，`FS_IMG` 指向本次运行副本。`make clean` 会清理仓库根目录中的默认镜像。

## 候选证据

根目录作为源码和构建入口。Cargo 中间产物、内核、测试镜像及原始日志按构建或运行批次保存。文档附带 [17 批串口与索引](docs/contest/evidence/)。队内 `contest/validation/` 目录另存完整记录，未随仓库分发。每次构建登记完整提交 SHA、分支、命令、退出值和各内核产物的 SHA-256。实际运行后再补镜像 SHA-256、QEMU 参数、串口、宿主退出值、来宾输出和用例判定。双架构启动、原盘 basic 检查与整盘复跑见 [运行验收](docs/ACCEPTANCE.md)。

## 历史 syscall 测例说明

下列路径来自旧版 syscall 测例工作树。使用那份工作树时，将 RISC-V 交叉工具链加入 `PATH`，例如 `export PATH=$PATH:/path/to/kendryte-toolchain/bin`。全部测例从 `user` 目录执行 `./build-oscomp.sh`，单个测例使用 `src/oscomp/build-single-testcase.sh`。产物位于 `user/build/riscv64`，供待测内核的 EXT4 文件系统使用。当前内核和探针从上面的仓库入口构建。
