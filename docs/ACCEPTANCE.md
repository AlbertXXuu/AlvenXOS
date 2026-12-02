# RV64 运行验收

## 本机整盘复跑

使用干净源码构建 `kernel-rv`，然后通过 `make run-system arch=riscv64` 启动。`FS_IMG` 指定测试主盘，`AUX_IMG` 指定可选的第二块 VirtIO 盘，缺省时沿用根目录的 `disk.img`。内核按 1 GiB 单核 QEMU `virt` 配置构建。

原版 `pre-20250615` RV64 主盘是裸 EXT4。其 `basic-glibc/mount` 请求将 `/dev/vda2` 以 `vfat` 挂载。本机可以把原 EXT4 原样放入 MBR 第一分区，再添加一块真实 FAT16 第二分区。记录原 EXT4、复合盘和两分区哈希，在复合盘副本上运行。保留原镜像、测试程序及脚本字节。这份复合盘用于本机验收。

可写 VFAT 还需验证建文件、读回、卸载后重挂和冷启动仍能读取同一内容。整盘回执记录各组的来宾结果和真实退出，核对 cyclictest、netperf 的原脚本标记与进程清场。完整运行的验收以串口中所有接入组的结果和收尾状态为依据。

[团队集成分支](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/tree/integration/team-20261130)保留早期集成发布记录。每次交付须用实际候选的完整源码 SHA、构建配置、内核和盘的 SHA-256 绑定串口及结果。LoongArch64 和线上正式评测各自登记构建或运行回执。

### 默认与扩展 RV64

在同一候选上分别构建，并为两次运行保留各自的 `kernel-rv` 和镜像副本。默认使用 `make kernel-rv`，会显式跳过 iozone 和 iperf3。扩展使用 `ALVENX_TEST_IO=1 make kernel-rv`，会运行原镜像的 `/glibc/iozone_testcode.sh` 和 `/glibc/iperf_testcode.sh`。其余组在两次运行中各自核对。逐条保留跳过原因，检查组内结果、组进程清场、整盘结束标记以及最终只剩 init。

iozone 按原脚本执行八条命令，任一命令失败即停止。第八条的向量模式若由随盘程序报告不支持，登记实际结束状态和未测量模式。iperf3 逐项判定基础、并行、反向三类 UDP/TCP 共六项，并核对守护进程回收。

## 历史记录 · 2026-11-29 IPv4 UDP epoll

在 WSL Ubuntu 的 QEMU 8.2.2 上运行 `make run-system arch=riscv64`。使用 RV64 `virt`、1 hart、1 GiB、OpenSBI、VirtIO 块盘和网卡。宿主从 `127.0.0.1` 经 QEMU 用户态网络向来宾 UDP 端口 39024 依次发送一个字节 `A`、`B`。独立 12 MiB EXT4 镜像在 runner 的 `/glibc/basic/pipe` 槽位放入 epoll 专项 ELF。

| 检查 | 来宾实际结果 | 串口标记 |
| --- | --- | --- |
| 持续就绪 | 第一次收到 `EPOLLIN`。保留 `A`，第二次零超时等待返回 0。 | `ALVENX_EPOLL_PASS ET_NO_REPEAT` |
| 读空后重新就绪 | 读完 `A`，再读返回 `EAGAIN`。收到 `B` 后先用 `ppoll` 确认可读，随后的零超时 `epoll_pwait` 再次返回 `EPOLLIN`。读空与补包之间没有调用 epoll。 | `ALVENX_EPOLL_PASS ET_DRAIN_REFILL` |
| 单次触发与 MOD | 保留 `B`，组合使用 `EPOLLET` 和 `EPOLLONESHOT` 时只收到一次。再次 `EPOLL_CTL_MOD` 写入新的 64 位 `data` 后，恰好再次收到一次并读到新值。 | `ALVENX_EPOLL_PASS ONESHOT_MOD_REARM` |

三项均通过。串口出现 `ALVENX_EPOLL_OK`，来宾退出 0，宿主退出 0。这份回执覆盖上述三项 IPv4 UDP 行为。TCP、退出与管道 EOF 按各候选的独立回执验收。

| 固定输入或证据 | 标识 |
| --- | --- |
| GitLab 被测源码 | [`f09c41b259ddde777e8e496b5b193c888aeeb855`](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/f09c41b259ddde777e8e496b5b193c888aeeb855) |
| 本地等价源码 | `fba0a1a50ed5a0382f75370b6d2cce260f9ce8d3` |
| `kernel-rv` SHA-256 | `e938fc6a17a33e07871a989a76a10d9fa82f809c1ea3e8ca33baf5ede023fe75` |
| 专项 ELF SHA-256 | `7b6b037c24abf3de31c4cd4035a5106ed7385c513f631753b2bd1b996bec2086` |
| `probe.ext4` SHA-256 | `67ceb0f075463baddada50a3a3647ba06a6322ced05b56da45cecca6c9812f8d` |
| `serial.log` SHA-256 | `9d48247f21960c391979feaa1b79d63971d187120e1d916bb8c2e0a811d921ec` |

原始证据保存在 AlbertXXuu 本机的 `AlvenXOS-xdffff-epoll-rv64-runtime` 目录。复核先看 `checkpoints.txt`，再用 `qemu-effective-argv.txt`、`host-status.txt` 与 `runtime-inputs.sha256` 核对执行和输入。
