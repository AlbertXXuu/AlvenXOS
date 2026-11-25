# AlvenXOS 三人分工与整机验收

首期在同一个 RV64 候选上打通启动、用户程序执行、父子等待和管道退出回收。三人共同验收整机。分工用来明确谁先推进、谁负责交接，已有实现一起评审，后续任务按实际改动和进度认领。 [每日成果记录](DAILY_PROGRESS.md)

## 当前基线

已核验的队伍 `main` 快照是 `32cff5e3f6eed5b400d9e148226b0a4e6baaca57`。本地构建、QEMU 启动及 EXT4 挂载通过，`basic-glibc` 实测 **32 通过、0 失败、0 未跑**。最后写端显式关闭后可以读到 EOF，依靠子进程退出释放写端的对照用例仍超时。完整入口在 basic 结束后进入 `cyclictest -t1`，串口报告 `shm_unlink Bad address`，宿主在 65 秒时限退出 `124`。队伍最终候选 SHA 和正式必验范围待组长确认。

## 基础架构和代码入口

QEMU virt 与 OpenSBI 启动 ArceOS。ArceOS 初始化平台、内存、设备和调度，runner 通过 VirtIO 块设备挂载只读 EXT4，加载静态 ELF 并进入用户态。用户态系统调用由 trap 转入 runner，任务退出后释放资源并唤醒等待的父进程。

| 先看哪里 | 从哪里追踪 |
| --- | --- |
| [Makefile](../Makefile)、[平台设置](../platconfig/)、[QUICK_START.md](../QUICK_START.md) | 构建目标、镜像、QEMU 参数。 |
| [ArceOS 模块](../arceos/modules/)、[runner](../compat/oscomp-runner/src/) | ArceOS 提供平台与调度底座。runner 的 `main.rs`、`test_runner.rs` 负责初始化和测例入口。 |
| runner 的 `myfs.rs`、`ext4_vfs.rs`、`elf_loader.rs`、`test_elf_runner.rs` | 块盘挂载、文件读取、ELF 执行和初始用户现场。 |
| runner 的 `process.rs`、`task.rs`、`trap/`、`syscall.rs` | 任务、父子关系、用户态 trap、系统调用及 FD 表。 |

## 三人的任务和交付

### 我负责整机集成与 I/O

- 固定 WSL/QEMU 构建和启动方式、EXT4 镜像及测试输入。牵头 `Makefile`、`compat/tools/`、`myfs.rs` 和 `ext4_vfs.rs` 中的构建、盘和文件逻辑，负责把 ELF 与进程改动接进整机验收。
- 负责描述符槽位、文件对象和管道端点的释放语义。主要检查 `syscall.rs` 的读、关闭等函数和 `process.rs` 的 `FdTable`，核对继承、复制与关闭时的引用配对。
- 准备显式关闭与退出释放的两套现有管道夹具，比较串口并定位失败。交付镜像来源和 SHA-256、构建与启动命令、正反用例预期及实际结果。

### 组长兼任进程线负责人

- 沿用手头分支，负责进程创建、调度、退出、异常和父子等待。主要维护 `process.rs`、`task.rs`、`trap/` 和 `syscall.rs` 中的进程相关函数。
- 核对普通父子进程与主动让出。共同确定任务停止使用文件资源、交还 FD 表和发布退出状态的顺序，保证每个子进程的退出状态只被收割一次。
- 确认正式必验的架构和套件，登记完整候选 SHA，协调跨模块评审和合入。第一次同步发当前分支、完整 SHA、启动命令和第一个失败的串口。候选固定后补上必验清单与复跑入口。

### 另一位组员牵头专项复跑

一起看现有进程和 ELF 改动，整理手头修改、样例和日志。从候选的干净检出完成约定的专项复跑，回传通过、失败、未跑项目及首个失败串口。按工作量认领小范围补验或修复，涉及自己提交的用例由另一位组员交叉复核。

### 这一轮先交什么

- 我先提交 RV64 命令、镜像校验值和管道对照记录。已有进程或 ELF 改动的人贴出分支、完整 SHA 或待提交差异、已跑用例和首个卡点。
- 三人先并排看现有改动。碰到重复实现，先保留各自提交，用同一用例比较结果，再把合入方案和补验人员写进记录。涉及 `execve` 或退出回收时，一起核对接口。
- 组长确认集成 SHA 后安排复跑。每天把当日补丁、测试日志、结论和下一步补到 [每日成果记录](DAILY_PROGRESS.md) 对应日期。

## 共享接口怎么交接

| 接口 | 谁负责哪一段 | 合入前一起核对 |
| --- | --- | --- |
| 退出与 FD 表 | 组长确定任务在何处交还 FD 表。我负责最后一个持有者释放剩余槽位及管道端点。 | 显式关闭过的引用只扣一次。共享 FD 表仍有人使用时保持可用。 |
| ELF 与任务 | 大家先共同看已有 ELF 修复，按差异和用例确认后续负责人。装载侧交付地址空间、入口和栈，组长协调进程映像切换。 | 装载失败能回收临时资源，原进程继续运行。区分用户 ELF 装载与内核 ELF 修补，各跑对应入口。 |
| 跨模块改动 | 开工先登记要碰的模块或函数。可各自提交备选方案，评审时保留两边证据。 | 合入前确定唯一保留方案和复跑人，记录受影响的用例、命令和串口。 |

## 当前优先验收

| 优先项 | 做法 | 通过判据 |
| --- | --- | --- |
| 构建、启动与 basic | 用同一确认候选构建，在完整测试镜像上启动。 | 构建退出 `0`，出现 EXT4 挂载结果，逐项核对 basic 的 32 个来宾断言与退出值。 |
| 管道两种关闭 | 用同一内核依次启动显式关闭和随退出释放的专项镜像。 | 两种都收割到子进程的预期退出值 `31`、`47`，读空管道返回 `0`，串口有 `ALVENX_PIPE_EOF_OK`。 |
| 描述符对的失败回滚 | 用现有进程内用例覆盖只剩一个可用描述符、无效输出地址、输出跨页三类情形。管道和本地套接字对分别记录。 | 失败后可用槽位数和输出缓冲区字节保持原值。缺少对应夹具时记为未跑。 |
| 进程与装载补验 | 核对仍有写者时的数据传输、收割前的 EOF、故障退出与正常继续。两份静态 ELF 和坏输入分别跑。 | 写者存活时数据能传输。最后写端释放后父进程可以先读到 EOF 再收割。正常 A/B 输出各自标记并退出 `37`、`41`，缺失或损坏 ELF 后还能执行下一程序。 |

组长和我先跑完各自的专项，再把通过构建的候选交给复跑组员。完整套件的宿主退出值与各来宾用例结果分别记录。

## 构建和运行方式

在队伍仓库的干净检出里使用 WSL Ubuntu 或 Linux。现有条件为 Rust `nightly-2025-05-20`、`riscv64gc-unknown-none-elf`、QEMU 8.2.2、RV64 `virt`、单 hart 和 1 GiB。构建还需 `axconfig-gen`、GNU Make、Python 3 和仓库所需的 Rust 扩展。以下离线命令需要依赖已进入本地 Cargo 缓存。

使用组内提供的解压镜像副本。已核验的完整镜像来自 oscomp `pre-20250615`，解压后 4 GiB，SHA-256 为 `95973543db6b84a9a5e70f30da466ce292867aff5b689fb14c88dc9406e378b8`。两种管道用例分别使用对应的专项 EXT4 镜像。

~~~bash
git branch --show-current
git rev-parse HEAD
git status --short
rustc --version
qemu-system-riscv64 --version
CARGO_NET_OFFLINE=true make kernel-rv

image=/path/to/sdcard-rv.img
sha256sum kernel-rv "$image"
export ALVENX_QEMU="$(command -v qemu-system-riscv64)"
shim="$(mktemp -d /tmp/alvenxos-qemu.XXXXXXXX)"
cat > "$shim/qemu-system-riscv64" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
args=()
for arg in "$@"; do
    if [[ "$arg" == user,id=net ]]; then
        arg=user,id=net,restrict=on
    fi
    args+=("$arg")
done
printf 'QEMU argv:'
printf ' %q' "$ALVENX_QEMU" "${args[@]}"
printf '\n'
exec "$ALVENX_QEMU" "${args[@]}"
SH
chmod +x "$shim/qemu-system-riscv64"
status=0
PATH="$shim:$PATH" FS_IMG="$image" MEM=1G SMP=1 \
    timeout 65s make run-system arch=riscv64 > rv64-serial.log 2>&1 || status=$?
printf 'host_exit=%s\n' "$status"
~~~

替换为各自的专项镜像后，管道对照各用 `timeout 30s`，串口用不同文件名保存。在 `basic-glibc` 分组内逐项核对名称、来宾输出和退出值。宿主退出 `124` 时记录超时所在阶段和串口最后到达的位置。

## 队内安排和结果记录

| 拟定队内节点 | 确认事项 |
| --- | --- |
| 11 月 27 日前 | 组长确认候选范围和进程分支，我同步整机入口及管道首个失败。 |
| 12 月 6 日 | 在同一版本核对启动、静态 ELF、普通父子等待和管道对照。 |
| 12 月 8 日 | 冻结已验收的功能、候选 SHA、镜像和必验矩阵，登记待处理项和负责人。 |
| 12 月 15 日前 | 完成队内签收，设计文档、整机命令和独立复跑记录引用同一版候选。 |

首期验收通过后，先补内存隔离和故障恢复，要求一个用户任务退出或故障后，另一个任务继续执行且资源回到预期占用。随后推进线程和 SMP、持久化存储、驱动和网络，再做 Shell、基础工具和图形用户态。第二架构和扩展套件各用独立的构建、启动及功能记录。组长确认比赛必验范围后，将相应项目纳入当前候选验收。

每个结果或评审沿用下面的记录格式，失败时先写最早出现的问题。

~~~text
模块与改动路径
分支和完整提交 SHA
实际命令、工具版本、镜像与内核 SHA-256
用例预期及实际结果
通过、失败、未跑数与宿主退出值
首个失败的串口行和接手人
~~~

## I/O 与我的开工清单

- **固定整机输入。** 把 RV64 构建命令、QEMU 参数、完整镜像和两份管道镜像的来源与 SHA-256 给组员。交付可复跑的构建和启动记录。
- **验收基础 I/O。** 从 VirtIO 块设备、`myfs.rs` 和 `ext4_vfs.rs` 追到 `sys_openat`、`sys_read`、`sys_lseek`、`sys_close`。用只读 EXT4 核对已知字节、游标、EOF 和关闭后报错，用 `memfs.rs` 核对内存文件写后读回，检查标准输出和标准错误能到串口。
- **完成 FD 与 IPC 交接。** 我维护 FD 槽位、关闭和管道端点引用，组长负责退出时交还 FD 表。两人合验显式关闭、退出释放、共享表仍有持有者三条路径。分别验收 `syscall.rs` 的 `pipe2` 和 `net.rs` 的本地 `socketpair` 创建失败时的回滚。
- **交付复跑记录。** 每项记录候选 SHA、命令、输入校验值、通过／失败／未跑和首个失败日志。由约定组员从干净检出交叉复跑。

EXT4 持久化写入、交互式终端、端到端网络 I/O 和更多设备驱动列为后续模块。若组长确认其中有正式必验项，再排入当前候选。
