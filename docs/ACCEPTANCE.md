# RV64 运行验收

## 2026-11-29 · IPv4 UDP epoll

在 WSL Ubuntu 的 QEMU 8.2.2 上运行 `make run-system arch=riscv64`。使用 RV64 `virt`、1 hart、1 GiB、OpenSBI、VirtIO 块盘和网卡。宿主从 `127.0.0.1` 经 QEMU 用户态网络向来宾 UDP 端口 39024 依次发送一个字节 `A`、`B`。独立 12 MiB EXT4 镜像在 runner 的 `/glibc/basic/pipe` 槽位放入 epoll 专项 ELF。

| 检查 | 来宾实际结果 | 串口标记 |
| --- | --- | --- |
| 持续就绪 | 第一次收到 `EPOLLIN`。保留 `A`，第二次零超时等待返回 0。 | `ALVENX_EPOLL_PASS ET_NO_REPEAT` |
| 读空后重新就绪 | 读完 `A`，再读返回 `EAGAIN`。收到 `B` 后先用 `ppoll` 确认可读，随后的零超时 `epoll_pwait` 再次返回 `EPOLLIN`。读空与补包之间没有调用 epoll。 | `ALVENX_EPOLL_PASS ET_DRAIN_REFILL` |
| 单次触发与 MOD | 保留 `B`，组合使用 `EPOLLET` 和 `EPOLLONESHOT` 时只收到一次。再次 `EPOLL_CTL_MOD` 写入新的 64 位 `data` 后，恰好再次收到一次并读到新值。 | `ALVENX_EPOLL_PASS ONESHOT_MOD_REARM` |

三项均通过。串口出现 `ALVENX_EPOLL_OK`，来宾退出 0，宿主退出 0。运行只覆盖 IPv4 UDP 的上述三项。TCP 专项、队伍集成候选的退出资源回收与 `wait4` 前管道 EOF、正式评测仍待验收。

| 固定输入或证据 | 标识 |
| --- | --- |
| GitLab 被测源码 | [`f09c41b259ddde777e8e496b5b193c888aeeb855`](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/f09c41b259ddde777e8e496b5b193c888aeeb855) |
| 本地等价源码 | `fba0a1a50ed5a0382f75370b6d2cce260f9ce8d3` |
| `kernel-rv` SHA-256 | `e938fc6a17a33e07871a989a76a10d9fa82f809c1ea3e8ca33baf5ede023fe75` |
| 专项 ELF SHA-256 | `7b6b037c24abf3de31c4cd4035a5106ed7385c513f631753b2bd1b996bec2086` |
| `probe.ext4` SHA-256 | `67ceb0f075463baddada50a3a3647ba06a6322ced05b56da45cecca6c9812f8d` |
| `serial.log` SHA-256 | `9d48247f21960c391979feaa1b79d63971d187120e1d916bb8c2e0a811d921ec` |

原始证据保存在 AlbertXXuu 本机的 `AlvenXOS-xdffff-epoll-rv64-runtime` 目录。复核先看 `checkpoints.txt`，再用 `qemu-effective-argv.txt`、`host-status.txt` 与 `runtime-inputs.sha256` 核对执行和输入。
