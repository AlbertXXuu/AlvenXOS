# AlvenXOS
## [在线阅读华东区域赛设计报告（PDF，167 页）](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/main/docs/contest/design-report.pdf)
[下载完整报告](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/raw/main/docs/contest/design-report.pdf?inline=false) · [离线证据包（ZIP）](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/raw/main/docs/contest/AlvenXOS-evidence.zip?inline=false) · [预览答辩稿（43 页）](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/main/docs/contest/defense.pdf) · [下载答辩 PPTX](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/raw/main/docs/contest/defense.pptx?inline=false) · [配套讲解稿（PDF，28 页）](docs/contest/design-brief.pdf) · [双架构验收](docs/contest/p0/README.md)

<img src="docs/contest/assets/AlvenXOS-icon.png" alt="AlvenXOS" width="80" align="right"> AlvenXOS 面向操作系统设计赛的内核实现方向，支持 RV64 与 LoongArch64。ArceOS 提供平台初始化、页表、调度和 VirtIO 支撑，`compat/oscomp-runner` 负责装载用户 ELF、适配 Linux ABI，并实现进程管理和 I/O。 [报告导读、实验索引与图标](docs/contest/README.md)

**双架构验收通过。** 首批使用[实测源码 `8c7db19`](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/8c7db1957dd056c141322cb84e442fb6de1c8753) 在 QEMU 10.0.2 上按架构各冷启动一次，均为单核、1 GiB。两种架构的 glibc 和 musl 各完成 basic 32/32、定向 LTP 5/5、netperf 5/5。152 次清场均零残留，两个 netperf 会话各需终止一个后台任务。两次宿主退出均为 0，终场均只余 init。[脚本复跑](docs/contest/p0/rebuild/runs.tsv)重新构建后四组再次通过，仅龙芯 glibc 的 netperf 需要补杀一个后台任务。

**离线复核。** 解压证据包后，在 `AlvenXOS-evidence` 目录执行 `python3 -B verify.py`（Python 3.10 及以上）。如已检出完整仓库，按[实测附录](docs/contest/appendix.md)复核两批记录、历史实验及校验程序。实际启动所需的两份测试盘和工具链见[复现说明](docs/contest/p0/README.md)。

## 从启动到用户态

RV64 通过 OpenSBI 进入内核。LoongArch64 使用 RAM 跳板进入内核。ArceOS 初始化内存、设备和调度后，runner 经 VirtIO 块设备读取 EXT4，并通过 ELF 装载器准备地址空间、用户栈与陷入上下文。RV64 的 `ecall` 和 LoongArch64 的 `syscall` 进入各自的陷入入口，再交给 Linux 系统调用分派。

| 路径 | 实现边界 |
| --- | --- |
| [ELF 装载](compat/oscomp-runner/src/elf_loader.rs)、[trap](compat/oscomp-runner/src/trap/)、[系统调用](compat/oscomp-runner/src/syscall.rs) | ELF 映射和初始栈，用户与内核现场的保存和恢复，Linux 调用号、架构相关参数、用户地址拷贝及 errno。 |
| [地址空间](arceos/modules/axmm/src/aspace.rs)、[进程](compat/oscomp-runner/src/process.rs)、[任务](compat/oscomp-runner/src/task.rs) | `fork/clone` 分别处理独立与共享地址空间，私有映射由缺页路径处理写时复制。任务退出进入 `on_process_exit` 发布等待状态。退出时交还 FD 表、共享表最后持有者释放和父进程先读到管道 EOF 再 `wait4` 属于候选验收条件。 |
| [块盘入口](compat/oscomp-runner/src/myfs.rs)、[EXT4 VFS](compat/oscomp-runner/src/ext4_vfs.rs)、[内存文件](compat/oscomp-runner/src/memfs.rs) | 只读 EXT4 根盘与挂载点、可写内存文件、`/proc` 和设备节点。描述符读写经打开对象分派到文件、管道、设备或套接字。 |
| [设备模块](compat/oscomp-runner/src/drivers/)、[IRQ](compat/oscomp-runner/src/irq.rs)、[PLIC](compat/oscomp-runner/src/plic.rs) | 跟随平台注册块设备和网卡。串口接收中断进入字符设备队列，控制台输出经 HAL。 |
| [网络 ABI](compat/oscomp-runner/src/net.rs)、[axnet](arceos/modules/axnet/) | `axnet` 与 smoltcp 提供协议栈，runner 提供 IPv4 TCP/UDP socket、绑定、连接、监听、收发与就绪通知的 Linux 接口。 |

AlbertXXuu 负责 VFS、设备驱动与网络。进程、龙芯适配及内存分工与待核事项见[配套讲解稿第 11 章](docs/contest/design-report.md)。

## 仓库入口与构建

| 路径 | 内容 |
| --- | --- |
| [Makefile](Makefile)、[平台配置](platconfig/)、[Rust 工具链](rust-toolchain.toml) | 根目录是构建入口。平台配置定义 RV64 和 LoongArch64 的内存、CPU 和设备布局。 |
| [ArceOS](arceos/)、[EXT4 读取](compat/ext4_view/)、[VirtIO 支撑](compat/virtio-drivers/)、[FAT 文件系统](compat/vendor/fatfs/) | 仓库内的平台、调度、内存和驱动代码，以及 Cargo 使用的本地依赖。外部 Rust 依赖的版本记录在 `arceos/Cargo.lock` 与 `compat/oscomp-runner/Cargo.lock`。 |
| [runner](compat/oscomp-runner/)、[工具](compat/tools/)、[C 探针](compat/tools/probes/) | 用户态装载和测例入口、构建与 QEMU 包装、内存和进程专项探针。 |

Linux 或 WSL 需 Git、GNU Make、GNU tar、Python 3.10 及以上、Rustup、Bash 与 binutils。RV64 另需 Linux 交叉 GCC 和同前缀的 `objcopy`。请先按[历史实测记录第 6.2 节](docs/contest/review-4528038.md)核对交叉工具及 glibc 的 `libgcc_s.so.1`。根 Makefile 使用固定的 Rust `nightly-2025-05-20`，并关闭 Rustup 自动安装。第一次构建时，从仓库根目录联网准备工具链和锁定的依赖。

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

## 验收范围与历史结果

[本轮原始串口及复核程序](docs/contest/p0/)随仓库保存。默认构建产物与启用三组测试的专项内核分别登记。同一版的四组合十二套整盘、多核长稳和实板运行仍待验证。更多测试入口见[运行验收](docs/ACCEPTANCE.md)。

[12 月 21 日联调](docs/contest/evidence/integration/README.md)保留龙芯网络和 RV64 EXT4 的 12 份记录。[早期 17 批记录](docs/contest/evidence/runs.tsv)和[历史设计文档](docs/contest/history/design-report-4528038.pdf)沿用各自的源码与运行条件，含已知失败。执行 `python3 -B docs/contest/verify_evidence.py` 可复核历史归档一致性。

## 历史 syscall 测例说明

下列路径来自旧版 syscall 测例工作树。使用那份工作树时，将 RISC-V 交叉工具链加入 `PATH`，例如 `export PATH=$PATH:/path/to/kendryte-toolchain/bin`。全部测例从 `user` 目录执行 `./build-oscomp.sh`，单个测例使用 `src/oscomp/build-single-testcase.sh`。产物位于 `user/build/riscv64`，供待测内核的 EXT4 文件系统使用。当前内核和探针从上面的仓库入口构建。
