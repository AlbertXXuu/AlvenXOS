# AlvenXOS 双架构操作系统内核设计

**内核实现赛道 · 队内评审稿**　|　实测记录截至 2026 年 12 月 16 日　|　[构建入口](../../README.md) · [验收约定](../ACCEPTANCE.md) · [内核实现说明](../kernel-internals.md)

AlvenXOS 要让同一批 Linux 用户程序在 RV64 和 LoongArch64 上完成真实工作。我们用两个问题检查设计是否成立。第一，根盘保持只读时，来宾 Git 能否连续提交、克隆并校验对象库？第二，调度时钟为 100 Hz 时，要求睡眠 1 ms 的线程能否及时恢复，同时保留定时信号与 CPU 记账？

在 `7a031a6` 的 RV64 开发盘上，Git 完成了 14 个步骤。龙芯 musl 定时器专项中，1 ms 睡眠中位数从 9.999 ms 降至 1.203 ms，但后续集成版的两种 libc 都停在首项 UDP 网络测试。**最新主线 `ec337ec` 的四组 basic 合计 128/128，五项定向 LTP 合计 20/20。本轮请优先评审只读根盘与可写文件的边界、一次性定时器的重装条件，以及网络阻塞的复现方案。** 目前没有这批版本的赛方有效成绩或实板验收记录。

## 1. 评审对象与版本边界

| 记号 | 代码身份 | 本文采用的证据 |
|---|---|---|
| 起点 | [`32cff5e3f6eed5b400d9e148226b0a4e6baaca57`](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/32cff5e3f6eed5b400d9e148226b0a4e6baaca57) | 本仓库可追溯的首个提交，已经包含 ArceOS 及多进程 runner。上游各组件引入点另见第 7 节 |
| A | [`7a031a63638fe072be8279698ebf1f875c5a91f3`](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/7a031a63638fe072be8279698ebf1f875c5a91f3) | 三笔变更发布前的 GitLab `main`，树 `22e9ff1839cf913f6449bcae81ec18dd8d6ce757`。双架构基础、RV64 整盘、另编的诊断入口各自记账 |
| B | A → [`4c485ffe540942233cd62c3abc8d68986c77a7c9`](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/4c485ffe540942233cd62c3abc8d68986c77a7c9) → [`5be8c3c948d458de29b6909b8790e4f0b56e2e5e`](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/5be8c3c948d458de29b6909b8790e4f0b56e2e5e) | 两笔已随 D 发布的提交分别修正 UnixBench 制盘权限、接入龙芯 core 与等待状态。组合后复核 basic、时钟与网络 |
| C | B 加最近期限唤醒补丁，再加重装保护。两个阶段各有独立内核 | 龙芯 musl 三项 LTP。保留第一阶段超时和第二阶段成功的记录 |
| D | [`ec337ec65654613f74b878e4ce6de443497b25e6`](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/ec337ec65654613f74b878e4ce6de443497b25e6)，树 `a70312e52fd50c13c3388705b652b78d6ceef500` | 本稿对应的已发布 `main`。从 B 到 D 的二进制格式 Git 差异与 C 完整补丁的 SHA-256 相同。五项 LTP 与网络使用另外编译的内核 |

下文源文件链接指向文档分支所基于的 D 版实现。[A 至 D 的差异](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/compare/7a031a63638fe072be8279698ebf1f875c5a91f3...ec337ec65654613f74b878e4ce6de443497b25e6)可逐文件查看。基础用例、整盘和诊断内核即使来自同一提交，也不能互换测试结论。

## 2. 总体架构与分工

两端共享系统调用语义和进程对象。启动入口、陷入现场、总线和时钟由架构相关代码处理。测试程序是普通来宾进程，runner 在内核中负责装载、限时、回收和输出结果。

![图 1　RV64 与 LoongArch64 从各自的陷入入口进入同一系统调用分派，进程、文件和网络服务分别使用所示的支撑模块。](figures/architecture.png)

**图 1　双架构内核分层。** 箭头表示从来宾程序进入内核的主要调用方向。以打开文件为例，RV64 的 `ecall` 和龙芯的 `syscall` 都进入共享分派，之后按同一套路径和描述符规则处理。图中的平台层为各模块提供底层能力。

**启动边界。** RV64 从 OpenSBI 进入内核。龙芯将跳板置于已加载内核段之后的 RAM，避开 QEMU 的固件闪存映射。[构建脚本](../../compat/tools/build_runner.sh)分别选择 MMIO 和 PCI 总线。ArceOS 完成内存、设备、文件系统和调度初始化。[runner 主入口](../../compat/oscomp-runner/src/main.rs)安装陷入处理、启用时钟、登记设备并创建常驻的 PID 1。这个 PCB 负责接管孤儿进程，正常终场只应剩它。

**内存边界。** [地址空间](../../arceos/modules/axmm/src/aspace.rs)区分共享映射与私有页，私有映射经缺页路径处理写时复制。按需分配减少未使用页的占用，但把开销移到首次访问。A 已加入匿名页预分配、已有映射填充和 RV64 非活跃页回收。评价压缩与回收时要同时测可用页、恢复延迟和数据完整性，单看分配成功次数会漏掉恢复错误。

### 三人增量与复核责任

| 负责人 | 对照起点能定位的工作 | 交付前需补齐 |
|---|---|---|
| AlbertXXuu | VFS、驱动、网络与整机集成。I/O 输入 `db1260b`，可写 VFAT 与整机接入 `9d95cc0`，双架构验收 `99e6d13`，小文件读取 `0efbdc4` | 同版本原盘与开发盘清单、Git 与网络原始日志、复现容器 |
| 陈星宇（组长） | 进程、调度、退出和龙芯适配。龙芯移植输入 [`099b027`](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/099b027affc1d44252d9b436a8f55f1b1f960a76)，与 RV64 共同集成见 [`5a38c1d`](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/5a38c1d8c8923461b7b1ffef91de41beb3f582f0) | 复核 core 寄存器、重装与调度记账，确认实板和最终提交版本 |
| 内存负责人（队内署名“不如暂时没想到”，正式署名待确认） | 内存管理输入 [`9bf2827`](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/9bf28271e8f11b39d20f1db6cfa6cd338abac806) 涉及稀疏 fork、匿名共享、零页与压缩回读。A 中可查 `5ef0af8`、`fb5c303` 的预取与回收增量 | 补原始来源、个人改动清单、同内存上限的压力及回读数据 |

[早期集成提交](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/e3040ac016e6d48212b91a4075ebac7e24c22c6b)记录了内存与 I/O 两条分支作为快照输入的方式。表中列出的是职责及可核对的改动。共享提交、工具生成的提交与本地补丁由对应负责人复核署名，不能仅凭作者字段划分个人贡献。

## 3. 运行链一 · 从 VirtIO 块盘到 Git 对象库

### 3.1 读入程序与提交写入分开处理

![图 2　从 VirtIO 读入只读 EXT4 上的 Git 程序，经系统调用把临时文件发布到内存中的 /tmp。](figures/git-io.png)

**图 2　RV64 开发盘中的读写边界。** 沿蓝色箭头从左向右读入程序，再沿紫色箭头从右向左追踪写入。两份对象库都在本次启动的可写目录里，原盘可以留作独立校验。

1. [块设备层](../../compat/oscomp-runner/src/drivers/blockdev.rs)把整盘和分区注册成磁盘区域。[myfs](../../compat/oscomp-runner/src/myfs.rs)先尝试从整盘读 EXT4，失败再查 `/dev/vda1`。两处都失败会退回 RAM 文件系统。验收必须同时看到 EXT4 挂载成功和盘内 ELF 真正执行，只有启动横幅不足以证明读到了指定盘。
2. [EXT4 适配层](../../compat/oscomp-runner/src/ext4_vfs.rs)提供目录、文件和元数据读取。[ELF 装载器](../../compat/oscomp-runner/src/elf_loader.rs)准备映射、栈和陷入上下文。两架构经各自的 [RV64 入口](../../compat/oscomp-runner/src/trap/mod.rs)及[龙芯入口](../../compat/oscomp-runner/src/trap_la64/mod.rs)进入同一[系统调用分派](../../compat/oscomp-runner/src/syscall.rs)。
3. 描述符槽位引用打开对象。[内存文件层](../../compat/oscomp-runner/src/memfs.rs)处理可写名称、元数据和覆盖内容。挂载的 [VFAT](../../compat/oscomp-runner/src/vfat.rs) 走独立后端。只读根盘可反复校验输入，也意味着开发盘上在 `/tmp` 完成的 Git 提交只证明本次启动内的文件语义。持久化必须另验卸载、重挂与冷启动。
4. Git 会先生成临时内容，再用重命名发布文件。A 的 `sys_renameat` 先取得旧、新路径所在的文件系统，跨文件系统返回 `EXDEV`，覆盖挂载点返回 `EBUSY`。在写入和属性锁保护下检查目标是否存在。`RENAME_NOREPLACE` 遇到已有目标返回 `EEXIST`。交换路径只在支持的后端执行，当前 VFAT 和 ext2 路径拒绝该选项。

### 3.2 两个能区分故障来源的实测

**Git 发布文件。** 历史提交 `e2bf230` 的初始化在零标志 `renameat2` 返回 `ENOSYS` 处失败。A 的 RV64 专用开发入口在 QEMU 8.2.2 上执行 Git 2.49.1，ELF 解释器为 `/lib/ld-musl-riscv64.so.1`，盘上与来宾的 `/usr/bin/git` 模式均为 0755。14 个步骤退出均为 0，覆盖初始化、两次提交、默认本地克隆、父提交与检出内容比对、两端 `git fsck --full --strict` 及清理。另在整盘的两个目录核对 `renameat201` 和 `renameat202`，四次均通过。开发入口和整盘的内核、输入及判据各自独立。

**UnixBench 执行权限。** 原盘的两个脚本均为 0644，且缺少 `sort.src`。在 RV64 原盘上，两个目录的 SHELL1、8、16 均在执行 `multi.sh` 时得到 `EACCES`。保持诊断内核不变，仅在独立输入盘恢复执行位和原始排序输入，六项均产生正样本。这个对照同时改变两个输入条件，首个拒绝执行的位置由原盘跟踪单独确认。B 的第一笔提交修改[制盘工具](../../compat/tools/make_suite_disk.sh)，保留已有的输入补齐条件，分别处理 `multi.sh` 与存在的 `tst.sh`。内核继续执行权限检查。原盘六次失败仍计入整盘结果。

## 4. 运行链二 · 线程睡眠、定时信号与退出回收

### 4.1 短睡眠和 CPU 记账使用不同的到期条件

当用户线程请求睡眠，内核从单调时钟计算截止时刻，借等待队列阻塞任务。每核 [TimerList](../../arceos/modules/axtask/src/timers.rs) 保存唤醒事件和任务票号。若另一路通知已唤醒任务，过期票号会让旧事件失效。这样一次等待只解除一次阻塞。

B 在龙芯上用 100 Hz 周期中断检查到期任务。对于刚错过一次检查的 1 ms 请求，下一次调度检查可能还要等近 10 ms。直接提高调度频率会同时增加调度和记账次数。D 沿用 RV64 的每核截止时间队列，保留两个时点。

- **下一次硬件中断**取最早睡眠目标和下一调度时点中较早者。队列里的墙钟时刻先扣除 epoch 偏移，再与单调时钟域的调度时点比较。
- **下一次调度记账**保持原有 10 ms 相位。提前到来的唤醒中断处理过期事件并重装，只有跨过调度时点才推进调度时钟。用户态和内核态分别处理用户时间和待结算的内核时间。

![图 3　若在第 1 ms 请求睡眠 1 ms，周期检查到第 10 ms 才处理，最近期限唤醒可在第 2 ms 触发中断。](figures/deadlines.png)

**图 3　周期检查与最近期限唤醒。** 在这个示例中，D 于第 2 ms 检查唤醒事件，第 10 ms 仍按原相位记账。下方三个分支对应返回用户态前的重装保护。实际延迟见第 6.1 节。

龙芯 [HAL](../../arceos/modules/axhal/src/time.rs) 用平台计数单位换算绝对期限，饱和减法处理已过期目标，向上对齐到四个计数，最小为四。一次写入 TCFG，置使能位、清周期位。中断确认仍由[陷入入口](../../compat/oscomp-runner/src/trap_la64/mod.rs)写 TICLR。寄存器定义见 [LoongArch 手册第 7.6 节](https://loongson.github.io/LoongArch-Documentation/LoongArch-Vol1-EN.html#timer-configuration)。

### 4.2 为什么还需要重装保护

| 阶段 | 可观察事实 | 设计判断 |
|---|---|---|
| C 初版 | `clock_nanosleep04` 退出 0。串口第 139 行显示 `setitimer01` 设置成功，随后没有 SIGALRM，宿主 260 秒退出 124 | 设置调用成功只能证明定时请求已受理 |
| 原内核短采样 | QEMU 中断日志累计 32 次向量 11，到达上述串口阶段后约 15.6 秒未新增。另一次私有监视器采样间隔约 4 秒，PC 两次均为 `0x120004b00`，CRMD=`0x17`，ECFG=`0x804`，ESTAT=`0xb0000`，TCFG=`0xa0d0`，TVAL=0 | 两个采样点的全局中断和定时线路已使能，倒计时停用且无该 IRQ 待处理。未连续记录寄存器写入，仍不能还原最后一次失效的顺序 |
| C 加保护 | 同一原盘单核 musl，三个用例全部退出 0，收到 SIGALRM、SIGVTALRM、SIGPROF，三次清场均为 0，最终仅 init | 恢复路径通过一次实测。尚缺分支命中计数、多核迁移与长时间 CPU 记账对照 |
| D 集成复验 | 四组定向 LTP 均为 5/5。龙芯两个网络入口仍在 UDP_STREAM 超时 | 睡眠和信号用例已恢复，网络路径仍需单独定位 |

原来重复初始化相同周期时会直接返回。D 在[返回用户态](../../compat/oscomp-runner/src/trap_la64/mod.rs)前关闭当前核中断，再检查本核状态。已启用的定时器保持原样，定时 IRQ 已待处理时留给原中断入口。只有两者均为零才复用本核最早目标和原 `next_tick` 重装。这个分支不清 IRQ、不消费等待事件、不重置相位。

[ITIMER_REAL](../../compat/oscomp-runner/src/timer.rs) 保存在按线程组登记的实时时钟表中，工作线程和返回用户态前的检查共同服务到期事件。虚拟时间及统计时间定时器按实际记账推进。这解释了为何需要同时检查三种信号、睡眠精度和退出，而不能用单次时间读取判断整个时钟路径。

### 4.3 子进程退出也必须可验证

[进程退出](../../compat/oscomp-runner/src/process.rs)分离退出任务持有的文件描述符表和地址空间，最后的写端引用释放后，父进程才能读到管道 EOF。线程组还要协调组长退出、其余线程收尾、等待状态与孤儿回收。A 的 RV64 两目录中 `fork01`、`pipe02`、`pipe13`、`waitid10` 均有通过记录。

致命信号另有一个可核验的结果。[core 写入](../../compat/oscomp-runner/src/core_dump.rs)先检查 dumpable 和进程身份，按 `RLIMIT_CORE` 与 `RLIMIT_FSIZE` 较小者限制文件大小。保存实际架构的 ELF 头、通用寄存器和浮点状态，写入成功才发布带转储的退出状态。龙芯专用探针执行浮点除法，QEMU 记录 PC `0x200064` 和 ECODE 18，`waitid` 返回 `CLD_DUMPED`、`SIGFPE`，`waitpid` 状态为 136，core 大小 40,960 B。此证据绑定 A 加 core 补丁和探针入口。D 另以原盘 `waitid10` 复验。

## 5. 功能矩阵与剩余风险

除明确标注的 Git 开发盘外，以下批次使用 QEMU 10.0.2 的 `virt` 机器、单核、1 GiB 和临时写层。glibc、musl 指测试盘目录。动态程序的实际解释器须按 ELF 的 `PT_INTERP` 核对。原始测例输出、进程退出、会话清场和公开脚本回放分别记录，`reported` 只表示产出了指标。

### 5.1 当前主线 D

| 范围 | RV64 glibc | RV64 musl | 龙芯 glibc | 龙芯 musl |
|---|---:|---:|---:|---:|
| 冷启动、原盘挂载及 basic | 32/32 | 32/32 | 32/32 | 32/32 |
| 定向 LTP | 5/5 | 5/5 | 5/5 | 5/5 |
| 原脚本 netperf | 5/5 | 5/5 | UDP_STREAM 未返回 | UDP_STREAM 未返回 |
| 同版十二套连续整盘 | 待补 | 待补 | 待补 | 待补 |
| 实板 | 待补 | 待补 | 待补 | 待补 |

定向选集为 `fork01`、`waitid10`、`clock_nanosleep04`、`setitimer01`、`nanosleep01`。核对原始判据、逐例退出和清场。RV64 的定向批次同时运行网络组。龙芯第一轮编入两个目录，首组占满 260 秒，第二轮仅编入 musl，宿主限时 150 秒。两次宿主均退出 124，四个后续网络项目各自未执行，未取得组退出和清场。B 的龙芯两次网络回归也停在同一首项，当时宿主上限均为 260 秒。警告 `errno 92` 也见于成功运行，不能单独作为根因。

### 5.2 历史基线 A 的 RV64 整盘

同次启动依次运行两目录各十二组，宿主退出 0，1,768 条清场记录最终均为零，结束时仅 init。**24 组到达外层组尾，其中 23 组起止标记完整。** glibc 的 TCP_CRR 启动后整组超时，串口第 15920–15923 行可定位。部分压力会话使用了额外终止，零残留不等价于所有任务自然退出。

| 组别 | glibc | musl |
|---|---|---|
| basic / BusyBox / Lua | 32/32、55/55、9/9 | 32/32、55/55、9/9 |
| LTP，各执行 553 项 | 521 通过、0 失败、26 跳过或含 TCONF、6 仅记录 | 514 通过、5 失败、28 跳过或含 TCONF、6 仅记录 |
| libctest | 185 通过、30 失败、2 超时 | 217/217 |
| UnixBench | 24 通过、3 个 SHELL 失败 | 24 通过、3 个 SHELL 失败 |
| iperf / netperf | 6/6、4 项成功且末项中断 | 6/6、5/5 |
| cyclictest / libcbench / lmbench | 4/4、27/27、24/24 | 4/4、27/27、24/24 |
| iozone | 8 项仅记录 | 8 项仅记录 |

相对 `3606e20`，原有 43 项异常仍出现，新增上述脚本超时。A 的 glibc netperf 单独诊断 5/5，整组 9.733243 s，TCP_CRR 用时 5.105651 s，保留整盘失败。五项 musl LTP 失败在 Debian RV64 用相同程序和解释器复现，后续按断言排查。A 的独立 basic 回放中 RV64 musl 因 pipe 父子输出交错得 99/102，另外三组各 102/102。这里记录的是本地公开判分器回放。

## 6. 性能实验与复现

### 6.1 短睡眠对照

测试 LTP 20240524 的 `/musl/ltp/testcases/bin/nanosleep01`。对照组为 B 的两架构，实验组为 C 的龙芯重装版。两架构使用各自原盘上的 ELF。各组合独立启动 **1 轮**，下表给出该轮样本中位数。最后两列通过情况直接取 LTP 的逐档判据。样本数是单轮内部迭代数。

![图 4　龙芯 musl 单轮七档睡眠测试，B 有两档通过，C 七档通过。1 ms 档额外等待从 8.999 ms 降到 0.203 ms。](figures/sleep-overrun.png)

**图 4　龙芯 musl 的单轮对照。** 横轴表示额外等待时长，方块与圆点的水平距离表示改动幅度。以 1 ms 请求为例，B 的睡眠中位数为 9.999 ms，减去请求时长得到 8.999 ms。C 的对应值为 0.203 ms。100 ms 档两者只相差 0.115 ms，改进幅度随请求时长而变。

| 请求 ms | 样本数 | B RV64 中位数 ms | B 龙芯中位数 ms | C 重装后龙芯中位数 ms | B 龙芯 | C 龙芯 |
|---:|---:|---:|---:|---:|---|---|
| 1 | 500 | 1.147 | 9.999 | 1.203 | TFAIL | TPASS |
| 2 | 500 | 2.159 | 9.995 | 2.193 | TFAIL | TPASS |
| 5 | 300 | 5.168 | 9.994 | 5.234 | TFAIL | TPASS |
| 10 | 100 | 10.187 | 20.020 | 10.229 | TFAIL | TPASS |
| 25 | 50 | 25.210 | 30.068 | 25.252 | TFAIL | TPASS |
| 100 | 10 | 100.207 | 100.356 | 100.241 | TPASS | TPASS |
| 1000 | 2 | 1000.288 | 1003.215 | 1000.228 | TPASS | TPASS |

B 的 RV64 七档通过，龙芯两档通过。C 的龙芯七档通过。D 的五项选集增加 fork 与 waitid，龙芯 musl 1 ms 的单轮中位数为 1.166 ms，单独留作回归点。上述结果只描述对应的单核 QEMU 运行。

**下一轮实验设计。** 固定宿主 CPU、QEMU、输入盘、内存、编译选项及脚本时限。在每种架构和 libc 下分别交替运行 B 与 D，至少三轮独立冷启动，保留每轮原值。计时记录各档中位数与超限次数，netperf 同时记录吞吐量、事务率及完成次数，超时单列。内存组固定可用 RAM，记录匿名页工作集 MiB、回收页数、恢复延迟 µs 和回读校验。仅对同一条件下完成的运行汇总，另报告未完成次数。

### 6.2 从干净检出复现

在 Linux 或 WSL 上按[仓库安装说明](../../README.md)准备 Rust `nightly-2025-05-20`、两个裸机目标、构建辅助程序、RISC-V Linux 交叉 GCC/binutils 与 QEMU 10.0.2。先下载锁定依赖。启动前将两份原盘路径导出为 `FS_IMG_RV`、`FS_IMG_LA`，将 QEMU 固件目录导出为 `QEMU_DATA`，两个 QEMU 二进制置于 PATH。以下命令在 D 的独立、干净源码目录执行。

```bash
set -eu
test "$(git rev-parse HEAD)" = ec337ec65654613f74b878e4ce6de443497b25e6
test -r "$FS_IMG_RV" && test -r "$FS_IMG_LA" && test -d "$QEMU_DATA"
unset RUNNER_ONLY ALVENX_TEST_TRACE ALVENX_TEST_IO ALVENX_TEST_SUITES ALVENX_TEST_ABI ALVENX_LTP_CASES
export CARGO_NET_OFFLINE=true
make -j2 all
defaults=$(mktemp -d)
cp kernel-rv kernel-la "$defaults/"
sha256sum "$defaults/kernel-rv" "$defaults/kernel-la" "$FS_IMG_RV" "$FS_IMG_LA"
TIMEOUT=300 make check-dual-run
```

以上命令将默认产物复制到独立目录。basic 检查会重新构建专用内核，在打印的两个目录中写入串口、输入输出散列及宿主退出。复合盘由原 EXT4 作为第一分区，另加真实 FAT16 分区用于挂载测试，详细条件见[验收约定](../ACCEPTANCE.md)。不能把下载的裸 EXT4 直接标为同一复合盘。

下面是 D 的龙芯五项筛选及同条件启动示例。采用原回执中的受限用户网络和快照，避免引入额外的宿主端口转发。每次保存到全新目录。

```bash
out=$(mktemp -d)
export ALVENX_TEST_ABI=both ALVENX_TEST_SUITES=ltp
export ALVENX_LTP_CASES='fork01:60,waitid10:60,clock_nanosleep04:90,setitimer01:180,nanosleep01:180'
make -j2 kernel-la
cp kernel-la "$out/"
sha256sum "$out/kernel-la" "$FS_IMG_LA" >"$out/input.sha256"
rc=0
timeout -k 10s 290s qemu-system-loongarch64 -L "$QEMU_DATA" -machine virt \
  -kernel "$out/kernel-la" -m 1G -smp 1 -display none -monitor none \
  -serial "file:$out/serial.log" -drive "file=$FS_IMG_LA,if=none,format=raw,id=x0" \
  -device virtio-blk-pci,drive=x0 -no-reboot -device virtio-net-pci,netdev=net0 \
  -netdev user,id=net0,restrict=on -rtc base=utc -snapshot >"$out/host.log" 2>&1 || rc=$?
echo "$rc" >"$out/host-status.txt"
sha256sum "$out/kernel-la" "$FS_IMG_LA" >"$out/output.sha256"
cmp "$out/input.sha256" "$out/output.sha256"
echo "$out"
```

对照串口中的用例计划、子断言、退出值、`SUITE-CLEANUP` 及最后的 PCB 表。宿主超时、缺少组尾、用例未执行、`TCONF` 和只产出指标分别列示。复现 A 的 RV64 十二套时另取 A 干净源码，取消所有专项变量，仅显式设置 `ALVENX_TEST_ABI=both`，`make -j2 kernel-rv`，用 RV64 的默认 BIOS、VirtIO MMIO、受限用户网络、快照及 7,200 秒宿主上限。开发 Git、core 探针和调试日志还需要第 9 节注明的专用输入或入口。

### 6.3 复现本文插图

图 1 至图 4 均由[绘图程序](draw_figures.py)生成，仓库中已包含可直接查看的 PNG。图 1、2 按源码调用关系绘制，图 3 是时序示意，图 4 直接读取第 6.1 节表格中的 B、C 两列中位数与 LTP 判据。

在**文档分支**的仓库根目录使用 Python 3.9 及以上版本和 Pillow 10 及以上版本运行以下命令。程序会覆盖四张插图，不会启动 QEMU。当前图使用 Windows 微软雅黑与 Pillow 11.1.0。Linux 可使用 Noto Sans CJK，也可通过 `ALVEN_FONT` 和 `ALVEN_FONT_BOLD` 指定中文常规、粗体字体文件。

```bash
python -m pip install Pillow==11.1.0
python docs/contest/draw_figures.py
```

## 7. 基础版本、复用组件与授权

仓库的首提交提供工作起点。它不能替代第三方原始版本、历史许可和逐处来源标注。下表按 D 的清单、锁文件和随附说明列出关键依赖。复核入口为 [runner 清单](../../compat/oscomp-runner/Cargo.toml)、[runner 锁文件](../../compat/oscomp-runner/Cargo.lock)及 [ArceOS 清单](../../arceos/Cargo.toml)。

| 来源及版本线索 | 实际使用及本队改动边界 | 许可及待核项 |
|---|---|---|
| [ArceOS](https://github.com/arceos-org/arceos) 工作区 0.2.0，[axplat](https://github.com/arceos-org/axplat_crates) RV64 0.4.1、龙芯 0.4.2 | 复用启动、HAL、任务、地址空间与驱动框架。在仓内模块增加页面管理、每核唤醒和龙芯重装等逻辑 | 工作区与上述平台包声明 GPL-3.0-or-later OR Apache-2.0 OR MulanPSL-2.0。工作区版本号不能唯一定位引入提交 |
| [ext4-view](https://github.com/nicholasbishop/ext4-view-rs) 0.9.3，[包内记录](../../compat/ext4_view/.cargo_vcs_info.json) 为 `0c704fa3eed5f9faa47940f1c1b29e60f066f463` | 读根盘元数据和文件内容，块区域、路径路由与用户态语义由仓库代码接入 | MIT OR Apache-2.0，保留随包许可 |
| [rsext4](https://github.com/Starry-OS/rsext4) 0.9.2、[fatfs](https://github.com/rafalh/rust-fatfs) 0.4.0 | 分别用于 [ext2 后端](../../compat/oscomp-runner/src/ext2.rs)和 [VFAT 后端](../../compat/oscomp-runner/src/vfat.rs)。与只读 EXT4 根盘区分 | 分别为 Apache-2.0、MIT。核对本地 fatfs 引入点及修改 |
| [virtio-drivers](https://github.com/rcore-os/virtio-drivers) 0.13.0、[smoltcp](https://github.com/smoltcp-rs/smoltcp) 0.12.0 | 复用虚拟设备与网络协议栈。仓内 `compat/virtio-drivers` 0.7.5 在 runner 锁文件列为 `patch.unused`，构建归属按实际解析版本记录 | 分别为 MIT、0BSD。锁文件反映依赖解析，最终链接清单仍待导出 |
| [musl 1.2.5](../../compat/vendor/musl/README.md)、[glibc locale](../../compat/vendor/glibc-locale/README.md)、[libgcc](../../compat/vendor/libgcc/README.md) | RV64 解释器及四个调度调用的 ABI 补丁、Ubuntu 2.35-0ubuntu3 的 C.UTF-8 数据、交叉工具链展开运行库 | musl 以归档内 COPYRIGHT 为准，主体 MIT。locale 保留 COPYRIGHT 与 LGPL 文本。libgcc 保留 GPLv3 及 GCC Runtime Library Exception，核对实际工具链 |
| 内存分支 `9bf2827` 提及 xin-os | 需对照引入前后的映射、压缩和回收实现逐项核查 | 内存负责人补仓库地址、提交、复制或借鉴范围、文件内标注与授权。现阶段不能将整段归为本队原创 |

### 国赛优秀作品的参考范围

以下按 **PDF 文件从 1 开始的页序** 标注。2026 年的 Unicus、HITOS、拼好核来自[大赛官网](https://os.educg.net/#/index?TYPE=26OS_K)的“优秀作品开源”栏目。2025 年名次依据 [OS 赛道获奖目录](https://github.com/oscomp/os-competition-info/blob/main/os-kernel-winners.md)。以下正文用于设计表达和评审方法对照，图、文字、代码和成绩均未从样本移入本稿。早期研发是否另有借鉴，由各模块负责人逐项申报。

| 样本与实际阅读位置 | 本稿采用的组织方法与本队区别 |
|---|---|
| 哈工大（深圳）Unicus [Kairix 决赛文档](https://gitlab.eduxiji.net/educg-group-48535-3229427/T2026181239910993-776/-/blob/fbe3ce550e622265babd347996f92b8abc9dc2fa/Unicus%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf)，PDF 9、70 页，图 1-1、9-1 | 总览图区分公共层与架构入口，异常处理图并排说明两种路径。图 1 追踪本队两种陷入指令抵达同一 ABI 分派的位置 |
| 哈工大 [HITOS 内核设计文档](https://gitlab.eduxiji.net/educg-group-48535-3229427/T2026102139911088-2581/-/blob/284aab00884a779a5d693817c24b62a0d76f8e7b/HITOS%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf)，PDF 5、31 页，第 1、11 章 | 将总体依赖和一次用户程序执行过程分开解释。图 2 用 Git 程序读入和对象写入核对文件系统边界 |
| 杭电拼好核 [KernelX 设计文档](https://gitlab.eduxiji.net/educg-group-48535-3229427/T2026103369910030-2889/-/blob/12ac84b6401cbddf75ca937ad485f8437cb3dc1d/%E8%AE%BE%E8%AE%A1%E6%96%87%E6%A1%A3.pdf)，PDF 6、12 页，图 1、2 | 从系统结构细化到文件系统抽象。本文按实际后端区分只读 EXT4、内存文件与独立挂载，分别说明可验证的写入范围 |
| 火箭队 [RocketOS 决赛文档](https://gitlab.eduxiji.net/T202510213995926/oskernel2025-rocketos/-/blob/f8b51fbbf7ea1242391a3bfecc22e7bc47121a9d/docs/RocketOS%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf)，第 1、5 章，PDF 5–6、37、39 页 | 总体架构与模块调用分开呈现。AlvenXOS 将磁盘区域、只读根和可写目录分别纳入路径分析，解释谁接受写入、谁保持原始字节 |
| rustflyer [NighthawkOS 决赛文档](https://gitlab.eduxiji.net/T202518123995755/oskernel2025-nighthawkos/-/blob/main/NighthawkOS%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf)，第 2、6、7、10 章，PDF 7–8、51、75、94 页 | 先标明架构差异，再交代等待行为与参考来源。本队用已有 axtask 每核队列和任务票号解释唤醒，不把其异步调度结构套入本项目 |
| [Starry Mix 公开决赛文档](https://github.com/chyyuu/starry-mix/blob/main/%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf)，第 1、7、13 章，PDF 6–7、32、39、61 页 | 将上游组件和团队改动分列。对比其文件系统重构，本项目保留 ext4-view，只读路径更容易校验，代价是必须另证写入的持久性 |
| [NoAxiom 公开决赛文档](https://github.com/NoAxiom/NoAxiom-OS/blob/main/docs/final.pdf)，第 1、7、8、9 章，PDF 6–7、68、104、115–116 页 | 从完整应用检查内核接口。本文把 Git 的对象库一致性、来源库与克隆库的严格校验作为可重复判据 |
| 武大 [OSOSOS 公开决赛材料](https://gitlab.eduxiji.net/T2026104869910278/oskernel2026-ososos/-/blob/main/docs/%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf)，PDF 8、59–60 页 | 参考其开发过程和时钟分节方式。本队用固定周期、首次改造、失效现场及恢复版串联实测。仅作 2026 参赛资料参考 |

[Starry Mix 赛时仓库](https://gitlab.eduxiji.net/educg-group-36002-2710490/starry-mix)和 [NoAxiom 赛时仓库](https://gitlab.eduxiji.net/educg-group-36002-2710490/T202510336995214-148)匿名访问进入登录页，表中这两份正文来自队伍公开 PDF，未核对其与赛时仓库版本逐字一致。

## 8. 参赛条件、AI 使用与评审清单

### 8.1 届次和提交要求

暂按[组委会 2026 年全国赛内核实现页面](https://course.educg.net/pages/contest/contest.jsp?contestCID=0&contestID=Z7zWWwTfti0&my=false&tabDocID=3467784)及[《2026 年全国大学生计算机系统能力大赛操作系统设计赛技术方案》](https://cxcyglpt.dlutci.edu.cn/static/uploads/res/compattach/202605/20260508173342_4558.pdf)准备。该届全国赛决赛安排在 8 月。本稿引用的 12 月回执供后续国赛准备，目标届次、平台仓库和截止时间由组长按相应正式通知重新确认。

- **来源与过程，第 1–3 页。** 首次提交应标明基础版本，外部内容在使用位置注明出处，设计文档及答辩材料汇总用途、授权和本队增量。2026 方案要求初赛至少 8 次、决赛至少 4 次有说明的提交。需按参赛阶段核对有效记录，不能直接拿仓库总提交数抵充。
- **工程与许可，第 1、5–6 页。** 工程须有完整源码、编译辅助文件、与本地一致的 Docker 配置，并取得平台完整功能和性能测试记录及有效成绩。源码许可需符合 GPL、Apache、BSD、木兰中的至少一种，技术文档及答辩材料采用 [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/)。本稿记录要求，项目整体授权、文档发布授权及逐文件兼容性仍待队伍确认。
- **评审与实机，第 3–4、7 页。** 2026 初赛测例和过程材料各占 50%。决赛另含现场虚拟机和物理板卡测试、设计文档及答辩。VisionFive 2、2K1000LA 尚无本批实测。进展幻灯片、演示视频、最终答辩材料与正式回执另行准备。

### 8.2 AI 工具使用记录

| 环节 | 工具、交互与成果 | 复核状态 |
|---|---|---|
| 工程与验证 | 前期 Codex 项目会话按团队指令参与合并候选准备、运行入口适配、QEMU 诊断、定时器试验和回执汇总。本文以 Git 差异、原串口和散列核对结果 | 各人补当时实际模型、日期、输入输出、采纳的文件与改动、人工检查和完整交互存档。历史模型未确认的条目暂留空 |
| 本次设计稿 | OpenAI Codex，基于 GPT-6。团队委托阅读往届国赛设计，围绕本项目两条运行链撰稿并仅提交文档分支。反馈要求优先采用 GitLab 原件，发布后对齐 `ec337ec`。据此完成架构图、源码追踪、实测对照表、复现步骤和来源清单 | 本轮只读已有试验数据，未重新构建或执行测试。组长及模块负责人待复核技术表述、署名及许可。此表为交互摘要，原会话需另行保留 |

图示的原始输入是本队源码与第 6.1 节的实测表。团队要求从大赛侧栏的优秀作品中参考图文组织方法，并用代码生成图片。OpenAI Codex（基于 GPT-6）据此编写绘图程序、生成四张 PNG 并核对显示和数据。按团队反馈，插图采用 AlvenX 图表色板，保留线型与标记形状以区分数据系列。组内复核时可按第 6.3 节重新生成。

依据技术方案第 2 页，Git 提交记录、开发文档、设计文档和答辩 PPT 都要单列工具、模型、场景、产出及交互记录。提交前由三人比对开发记录与实际采纳差异，缺项如实注明。

### 8.3 下一次评审需要的证据

| 优先级 | 负责人 | 可验收的交付 |
|---|---|---|
| 阻塞 | 陈星宇、AlbertXXuu | 在同一龙芯网络负载对齐 UDP 收发、定时 IRQ、watchdog 唤醒和队列调度，分别取得双目录五项结果、组尾、清场与宿主退出。保留原时限及失败日志 |
| 阻塞 | AlbertXXuu | D 的双架构整盘记录，单列 RV64 TCP_CRR、libctest、UnixBench 和 pipe。核对 [tools/Dockerfile](../../tools/Dockerfile) 的 QEMU 7.0.0 和 [arceos/Dockerfile](../../arceos/Dockerfile) 的 9.2.4 与实测 10.0.2 的差异，补可复建镜像摘要 |
| 待验证 | 内存负责人、陈星宇 | 同限额回收压力及校验、多核定时迁移、真实板卡启动、外设和长稳记录。说明 CPU 数、时钟源、运行时间与失败条件 |
| 提交前 | 三人，组长汇总 | 固定线上提交、内核及盘散列，归档原始串口和判分版本，补平台流水号、可访问证据链接、个人增量与 AI 记录、授权和目标届次通知 |

## 9. 实测输入索引

以下为本机原始记录的定位信息。表中内核和盘散列均为 SHA-256。原盘、内核、开发入口差异与原始日志存放在队内证据目录，未随本 Markdown 上传。审阅时按批次目录和文件名索取，避免把本机绝对路径当作队友可访问的链接。默认构建产物用于核对构建，专项结果只对应下表指定的实跑内核。

### 9.1 盘与构建标识

| 盘 | 内容 | SHA-256 |
|---|---|---|
| RV | RV64 竞赛复合盘 | `d6cc78e723533edacdf09e3133bebdd97e0c763c00bd57547daa0b8b4549a7ed` |
| LA | 龙芯竞赛复合盘 | `9b6ad5b4faa5f19313fac5d029f1ba6289252206568068e62d5b1c1cd6c2bbf7` |
| Git | RV64 Git 开发用 EXT4 | `61a5a58565ca554a280c649383ffed3a1ee12afebd36827bffd9785814bd366f` |
| UB | RV64 UnixBench 受控开发盘 | `da8dbcd70bb4131a2b7557c00614f73ec7083f8de06ad9f2f477fa56d073c865` |

D 的默认构建 `CARGO_NET_OFFLINE=true make -j2 all` 退出 0。RV64 为 `75fff35c32317f7a9fdc4eef962d37c339bdddd4f03a7660e179ebe655eb164e`，龙芯为 `67745facef8a43da8e624783c309e15ad212c310452b8e069ab444804162276f`。未把下表的定向运行算入这两份默认产物。

| 额外输入 | SHA-256 |
|---|---|
| A 的 Git 诊断入口差异 | `01377a616b667c96c67909a6ff17fb70f98148622c3c27496b9f70ec88b85309` |
| Git 开发盘 smoke.sh | `133917d29a27369b2bd60c7e354c214eadfbb4bc73d27e518efe502539014ba6` |
| A 的龙芯 core 补丁 | `6760e309cf2499b09ba280d13d265cc86e5c85f5b530891ae414fc840cbac662` |
| B 到 C 初版 | `729e9931688dd85fe0879851a0f1506a4f838c1e391dd6b1c8a771cc97dfc8f7` |
| C 初版到恢复版 | `5146927babc62ade85d898b0ce8d1074f7df5f0897931520ee6f7d3418c244f5` |
| B 到 D 完整差异 | `39b2e52c085a92833029547a5414510ad7deef19d300f3746460b7b8e247fbda` |

### 9.2 原始运行批次

表中 25 个运行目录均核对过 `input.sha256` 和 `output.sha256`，每批前后一致。退出列是宿主退出码。先在对应批次中读取 `serial.log`、`host-status.txt` 和实际命令，再核对逐例报告。批次根目录按队内证据根目录相对定位。

| 代码与用途 | 盘 | 内核 SHA-256 | 退出 | 目录标识 |
|---|---|---|---:|---|
| D · RV64 basic | RV | `13fca3f3f156cd0219309ec56482b75d25a7fc265dac34fbe20e68eea4750c8d` | 0 | `发布/runs/check-dual-riscv64.vDxu4ZO2` |
| D · 龙芯 basic | LA | `9b0f24700519067428f93114749752ca61db4f151e54f5324459f39aac09a796` | 0 | `发布/runs/check-dual-loongarch64.ogCag27s` |
| D · RV64 五项及网络 | RV | `efea20af84d390d842c07f0a467586cec39da493328f60451f2708722393574c` | 0 | `发布/rv-ltp-net/run` |
| D · 龙芯五项 | LA | `bc3c58568423de2a5bf5d22e8db122d1ba2772814574834a8e6b3aca7767ee5f` | 0 | `发布/la-ltp/run` |
| D · 龙芯网络，停于 glibc | LA | `ce190fc69bc326d26b3f3854d52f9ea357c337d1688f2f4cda482cbb2e7853df` | 124 | `发布/la-net/run` |
| D · 龙芯网络，仅 musl | LA | `ffe17208b678ea1075f37dc7513601340012b278e0568637a83e778ac4321c4f` | 124 | `发布/la-net-musl/run` |
| B · RV64 basic | RV | `a7371ecb240f85ae41ba495de123cf5a9a82259559831060ed7111a97fc1e3bf` | 0 | `组合/runs/check-dual-riscv64.ciMNDoAE` |
| B · 龙芯 basic | LA | `49114dee74fefe43b5d9336e0015c25615de9b59ea77d069ee6cce16d187faef` | 0 | `组合/runs/check-dual-loongarch64.lpbHx2YW` |
| B · 龙芯网络，停于 glibc | LA | `66d1e28c6a2676d787b5697a6fda56c66b2db5bea2275ff951b890061f1e9a6e` | 124 | `组合/loongarch-netperf/run` |
| B · 龙芯网络，仅 musl | LA | `0f7e9bb3c0c3d35c1782ec691a7b60e1d6c8fed14bd96e1458e117b196eba200` | 124 | `组合/loongarch-netperf-musl/run` |
| B · RV64 musl 计时 | RV | `7be4e81f7f13ee256ef377e5db8fcf89f9d48e4f8f9e1b97988078c8369a7ec2` | 0 | `组合/rv64-clock-musl/run` |
| B · 龙芯 musl 计时 | LA | `e8138d6d533cfd0e53dc00ededb8cac502ed313523ecefef36582f6233ded099` | 0 | `组合/loongarch-clock-musl/run` |
| C · 龙芯 musl 初版 | LA | `5bfc855b7b2668f2f1e020b7d09b9e502a5c145fe910964b050af1c9fd07105d` | 124 | `组合/loongarch-deadline-musl/run` |
| C · 重装后龙芯 musl | LA | `c3e6db66c91c0d52aca78da74d7f3ee7ae94b603cea814b123bbac066900db28` | 0 | `组合/loongarch-deadline-musl-rearm/run` |
| A · RV64 basic | RV | `0e7b3568e4684179511d629ad3c05fe51a7570b141fd48134879b2925787d028` | 0 | `基础/runs/check-dual-riscv64.JSaalTYZ` |
| A · 龙芯 basic | LA | `9611eb8d3ee3424d083e94cfc05e0c69200127a4a820cb9a3878d1a8aa50760d` | 0 | `基础/runs/check-dual-loongarch64.TLlC6I4E` |
| A · RV64 整盘 | RV | `d226e389bb317b0856a3167e296bb6550d10a5f5f5a01e01043221e84899a8c3` | 0 | `整盘/rv64-dual-twelve/run` |
| A · RV64 Git 专用入口 | Git | `3c5ed1850d71dc34531cf7f74b8984b1841160ecbafa622a43243280a748b316` | 0 | `alvenxos-git-7a031a6.nyTF7HD3` |
| A · UnixBench 原盘诊断 | RV | `7c10aefb0b2f9f4dc71f26f1a5b5d7c6c826cb75c102fc9fe1f34421c3ad0f2e` | 0 | `脚本/stock/run` |
| A · UnixBench 开发盘对照 | UB | `7c10aefb0b2f9f4dc71f26f1a5b5d7c6c826cb75c102fc9fe1f34421c3ad0f2e` | 0 | `脚本/control/run` |
| A · RV64 glibc 网络诊断 | RV | `9e30344b2a88aa01520ecc29a286ac3d9169cfa9516f2af7697a27701dcb584b` | 0 | `alvenxos-netperf-7a031a6.uS3N77ZG/run` |
| A 加 core · 龙芯两目录 | LA | `7f21d6a04ddf0ea23577ed555b6512f998990a8e795e4d6fe61001f1b49b31b1` | 0 | `转储/run-la.8Q4IJypP/run` |
| A 加 core · RV64 两目录 | RV | `d5ab37ef3a92fde0439f17f9cca6a16a3f0b35fd63c36ca597a2ab2bc68a04d2` | 0 | `转储/run-rv.sSkAeMRx/run` |
| A 加 core · 龙芯正负探针 | LA | `eafd459bc4e7187fdc084d74193472cce313106531bd5338dff47ca584471585` | 0 | `转储/run-probe.mZ8W60Cb/run` |
| A 加 core · 龙芯浮点探针 | LA | `3bb4921a71c4262f45b9ae6773bebc414cf20dd9377ecc27ca6208a24a398163` | 0 | `alvenxos-la-fpe-7a031a6.9cRNPsM4/run` |

- 发布目录为 `alvenxos-release-7a031a6.pXoFid47`
- 组合目录为 `alvenxos-joint-7a031a6.rMi2ALfk`
- 基础目录为 `alvenxos-dual-basic-20261216-7a031a6.BxMLOTyA`
- 整盘目录为 `alvenxos-rv64-full-20261216-7a031a6.XLW4yK6P/7a031a63638fe072be8279698ebf1f875c5a91f3`
- 脚本目录为 `alvenxos-unixbench-20261216-7a031a6.o6yPShpj`
- 转储目录为 `alvenxos-la-core-7a031a6.tuzm29bJ`

C 初版的两次诊断采样另存于组合目录下的 `loongarch-deadline-musl/irq-sample` 与 `loongarch-deadline-musl/register-sample`。采样按预设时间结束，不覆盖 260 秒宿主超时的原记录。
