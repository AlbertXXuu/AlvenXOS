# 双架构运行验收

## 本机启动与整盘复跑

用干净工作树执行 `make all`，从同一提交构建 `kernel-rv` 与 `kernel-la`。QEMU 的 `virt` 机器使用 1 GiB、单核，RV64 使用 VirtIO MMIO，LoongArch64 使用 VirtIO PCI。`make run-system arch=riscv64` 和 `make run-system arch=loongarch64` 分别启动两架构。`FS_IMG` 指向对应测试盘，`AUX_IMG` 指向可选第二块 VirtIO 盘。验证时使用原盘的临时写层或独立副本。

原版 `pre-20250615` RV64 主盘是裸 EXT4。其 `basic-glibc/mount` 请求将 `/dev/vda2` 以 `vfat` 挂载。本机可以把原 EXT4 原样放入 MBR 第一分区，再添加一块真实 FAT16 第二分区。记录原 EXT4、复合盘和两分区哈希，在复合盘副本上运行。保留原镜像、测试程序及脚本字节。这份复合盘用于本机验收。

可写 VFAT 还需验证建文件、读回、卸载后重挂和冷启动仍能读取同一内容。整盘回执记录各组的来宾结果和真实退出，核对 cyclictest、netperf 的原脚本标记与进程清场。完整运行的验收以串口中所有接入组的结果和收尾状态为依据。

[团队集成分支](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/tree/integration/team-20261130)保留早期集成发布记录。每次交付须用实际候选的完整源码 SHA、构建配置、内核和盘的 SHA-256 绑定串口及结果。LoongArch64 和线上正式评测各自登记构建或运行回执。

### 发布前 basic 检查

将 QEMU 10.0.2 加入 `PATH`，指定两份原盘或由原盘制作的复合盘，然后执行：

~~~sh
FS_IMG_RV=/path/to/rv64-composite.img \
FS_IMG_LA=/path/to/loongarch64-composite.img \
QEMU_DATA=/path/to/qemu/share/qemu \
make check-dual-run
~~~

该入口为两架构构建只跑 basic 的内核，以临时写层运行双目录，校验每目录的 32 个原始程序、真实退出值、逐例清场和终场进程表。借助 `QEMU_BIN_RV`、`QEMU_BIN_LA` 可以显式指定 QEMU 二进制。日志与散列保存在命令打印的逐架构临时目录。整盘运行另外保留原脚本的全部结果和隐藏用例或真机回执。

### glibc 与 musl 原盘目录

正常构建依次访问原盘 `/glibc` 和 `/musl` 的 12 个套件入口。`ALVENX_TEST_ABI=glibc` 或 `musl` 只选择一个目录，`ALVENX_TEST_ABI=both` 明确选择两者。用 `ALVENX_TEST_SUITES=basic,ltp` 可以缩小验证范围。重建后登记实际内核散列，报告中的 glibc 和 musl 后缀以盘上目录为准。若需证明实际链接 ABI，另核对该 ELF 的 `PT_INTERP`。

用清单工具只读扫描原盘，按程序名和测试元数据生成 LTP 用例清单。`ALVENX_LTP_CASES` 可指定实跑范围和来宾限时。未设置时，RV64 与 LoongArch64 各自使用源码中的默认选集。只按实际执行、退出状态、子断言和清场结果登记通过，库存中其余程序保留原有待测状态。

~~~sh
libc=glibc
python3 compat/tools/rv64-suite-inventory.py "$original_ext4" --libc "$libc" \
  --ltp-tsv "$evidence/ltp.tsv" >"$evidence/inventory.json"
ltp_cases=$(awk '{print $1 ":" $2}' "$evidence/ltp.tsv" | paste -sd, -)
CARGO_NET_OFFLINE=true ALVENX_TEST_ABI="$libc" ALVENX_LTP_CASES="$ltp_cases" make kernel-rv
python3 compat/tools/rv64-suite-report.py --libc "$libc" \
  --inventory "$evidence/inventory.json" "$evidence/run"
~~~

BusyBox、Lua、cyclictest、iperf3 和 netperf 使用原脚本及脚本自己的逐项标记。basic、libctest、iozone、UnixBench、libcbench 和 lmbench 从原盘入口读取命令，再在原工作目录运行各项，以保留每项退出和清理回执。长运行用例设有来宾时限。libctest 依据测试包装器的 `Pass!` 或 `FAIL`，libcbench 依据每项实际测量，均保留程序退出值供对照。iozone 第八条若由随盘程序提示向量模式不支持，单独登记。iperf3、netperf 和 cyclictest 同时核对服务或工作进程清场。UnixBench 随盘缺少 `sort.src`，三个 SHELL 结果需要核对实际排序输入。lmbench 原版的 `lat_proc … exec` 早于复制 `hello`，只看到估计值时证据不足。

收集 `serial.log`、`host-status.txt`、包含完整源码 SHA 和实际运行盘路径的 `context.txt`、包含内核与实际运行盘散列的 `input.sha256`，以及运行后的散列。报告逐项记录通过、失败、跳过、超时和未运行，用 `reported` 标记只出现输出或包装器状态的条目。宿主退出和最终进程表独立登记。合并分段运行须使用同一源码、内核和镜像字节。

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
