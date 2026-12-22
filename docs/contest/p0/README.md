# 双架构统一验收 · 2026 年 12 月 22 日

[源码 8c7db19](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/8c7db1957dd056c141322cb84e442fb6de1c8753) 在两次冷启动中完成四组定向验收。下表采用首批实测，每种架构启动一次，先 glibc 后 musl，运行 basic、五个 LTP 用例及原盘 netperf 脚本。两次宿主退出均为 0，各用时 45 秒，最终进程表均只余 init。完整版本、源码树、UTC 起止、默认与实测内核、复合盘及两类串口摘要见 [runs.tsv](runs.tsv)。

| 组合 | basic | LTP | netperf | 清场后残留 | 向后台任务发出 SIGKILL |
| --- | ---: | ---: | ---: | ---: | ---: |
| [RV64 glibc](rv.txt#L161) | 32/32 | 5/5 | 5/5 | 0 | 0 |
| [RV64 musl](rv.txt#L706) | 32/32 | 5/5 | 5/5 | 0 | 1 |
| [LoongArch64 glibc](la.txt#L95) | 32/32 | 5/5 | 5/5 | 0 | 1 |
| [LoongArch64 musl](la.txt#L648) | 32/32 | 5/5 | 5/5 | 0 | 0 |

每组 fork01、waitid10、clock_nanosleep04、setitimer01、nanosleep01 分别有 2、5、4、18、7 条 TPASS。每组清场 38 次，其中 32 次对应 basic，5 次对应 LTP，1 次对应整个 netperf 脚本。共 152 次清场，两个需要补杀的会话均来自 netperf，见 [RV64](rv.txt#L1248) 与 [LoongArch64](la.txt#L644)。

## 从原串口核对网络结果

| 组合 | UDP_STREAM 发送 / 接收（Mbit/s） | TCP_STREAM（Mbit/s） | UDP_RR（次/s） | TCP_RR（次/s） | TCP_CRR（次/s） |
| --- | ---: | ---: | ---: | ---: | ---: |
| [RV64 glibc](rv.txt#L645) | 44.62 / 31.51 | 50.36 | 2493.57 | 2728.36 | 458.40 |
| [RV64 musl](rv.txt#L1190) | 37.44 / 31.39 | 41.99 | 2082.29 | 2307.57 | 491.28 |
| [LoongArch64 glibc](la.txt#L585) | 50.60 / 14.94 | 60.74 | 3082.39 | 3400.73 | 551.12 |
| [LoongArch64 musl](la.txt#L1137) | 44.24 / 14.69 | 52.35 | 2739.34 | 2836.56 | 589.85 |

四组均取得五项有效数值和结束标志。原日志保留套接字选项警告。每项为来宾回环单次观测，不能据此判断跨启动稳定性或推算 UDP 丢包率。[前一轮联调](../evidence/integration/README.md) 单列网络与 EXT4 的专项对照。同版十二套连续运行、多核、实板与平台评测不在本批范围。

## 离线核验

在完整仓库根目录执行 `python3 -B docs/contest/p0/verify.py`。成功时输出四组数值和 `P0 records passed`，进程返回 0。[校验器](verify.py) 复用仓内报告器，逐组检查架构、ABI、选集、断言、网络样本、退出、清场和终场，并核对摘要记录。离线复核读取随文文件，无需实物内核或镜像。

- [RV64 原始串口](rv/serial.log) 与 [LoongArch64 原始串口](la/serial.log) 保留串口字节。可读版移除 ANSI SGR、回车和每行末尾空白，统一 LF。检索时可直接使用 [rv.txt](rv.txt) 与 [la.txt](la.txt)。
- [RV64 启动参数](rv/qemu-effective-argv.txt) 与 [LoongArch64 启动参数](la/qemu-effective-argv.txt) 保留实参顺序，以文件名和 `$QEMU_DATA` 替代机器路径。各目录的 `input.sha256`、`output.sha256` 对应实际启动前后，内核和底盘摘要均相同。
- 初次报告调用使用 rv/la 简称且未按双 ABI 解析，报告器退出 2。随后在独立副本中按实际命令将 arch 写为 riscv64 或 loongarch64，取 `-kernel` 的值和 `-drive` 中的 file 字段，逐一匹配输入、输出清单后写入 context.txt 的 kernel 和 run_disk。仅按架构重放会缺失盘身份。每份报告均使用 `--multi-abi` 和对应的 `--libc`，四份 identity_incomplete 均为 false，源码、内核、盘三项完全对应。重放沿用原串口、时间及宿主状态。

## 用随文脚本再次实跑

[复跑清单](rebuild/runs.tsv)单独登记版本、默认与专项内核、镜像及串口 SHA-256。12 月 22 日 19:53 至 19:55（北京时间），在同一宿主清空继承变量，仅传入用户目录、临时目录、语言、工具路径和镜像环境，保留已有离线依赖。用 [688946f 的复现脚本](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/688946f87d2d0259f22eae5abd2e564e305a1b0d/docs/contest/p0/reproduce.sh)重新导出 `8c7db19`、编译并运行。脚本退出 0。两个专项内核与首批的二进制摘要不同，两份底盘各自与首批一致。

| 架构 | 复跑专项内核 SHA-256 | 原始串口 |
| --- | --- | --- |
| RV64 | `16f84aa446eb12c65f8ee75b9d47791d7f4e0dd21db441b6494e1bc9d564aaef` | [45 秒，宿主 0](rebuild/rv/serial.log) |
| LoongArch64 | `15cf195cddff14a0319afb563e0b4fa652f483c01444e0fd7db6605627547231` | [45 秒，宿主 0](rebuild/la/serial.log) |

复跑四组各通过 basic 32 项、LTP 5 项及 netperf 5 项，152 次清场后均零残留，终场均仅 init。复跑仅 LoongArch64 glibc 的 netperf 需要补杀一个后台任务。运行 `python3 -B docs/contest/p0/verify.py --rebuild` 可独立复核本批，清单中的可读文本摘要由原串口按上节规则现场计算。上文网络样本与设计报告引用的均为首批结果。

## 在 Linux 上重新构建并实跑

实测环境为 x86_64 WSL2、Linux 5.15.167.4、GNU Make 4.3、Rust nightly-2025-05-20（60dabef95）、QEMU 10.0.2。需要含上述源码提交的 Git 仓库、[工具链](../../../README.md#L36)、已备妥的离线 Cargo 依赖，以及[历史报告第 6 章](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/45280383f94065582852dc60e76a3d6157a27469/docs/contest/design-report.md) 所述的两份 EXT4 + FAT16 复合盘和 QEMU 环境。镜像未随仓库分发。将两套 QEMU 放入 PATH，下列示例路径替换为本地绝对路径。

```bash
export QEMU_DATA=/opt/qemu-bin-10.0.2/share/qemu
export FS_IMG_RV=/data/rv64-competition-composite-pristine.img
export FS_IMG_LA=/data/loongarch64-competition-composite-pristine.img
bash docs/contest/p0/reproduce.sh
```

[复现脚本](reproduce.sh) 在独立临时目录导出固定源码树，执行离线 `make -j2 all` 并保存默认产物。实测时以 `ALVENX_TEST_ABI=both`、`ALVENX_TEST_SUITES=basic,ltp,netperf` 和五项 LTP 清单分别构建两个专项内核。默认产物仅核构建。两次 QEMU 串行运行，均为 virt、1 hart、1 GiB、restrict=on、-snapshot，宿主上限各 330 秒。每次启动前核实底盘，结束后复算内核和盘的摘要。新运行目录可用 `python3 -B docs/contest/p0/verify.py --runs /实际目录/runs` 复核。重建内核单列实测摘要，构建路径可能影响二进制。

| 本批环境文件 | SHA-256 |
| --- | --- |
| qemu-system-riscv64 | `cb5c61ec284315e9d818c6f7d7a2dee5c60f74b4df3f454dd43cf8ae326b2d81` |
| qemu-system-loongarch64 | `6b29dbaf7b6166a2b7be640d22a96f850f3cc4f2ab56ec1f99cc83a4c137e1bb` |
| RV64 libgcc_s.so.1 | `e217643d8315bddf37281cc8bf048ceaf39ad25fd82521a47876164010f05372` |
| QEMU 数据目录清单 | `c5016e96c4d62c27c81f14c48b40df3b4c1e4afc90a270d60eaaef379fe2669c` |

数据目录清单摘要取自 `(cd "$QEMU_DATA" && find . -type f -exec sha256sum {} + | LC_ALL=C sort -k2 | sha256sum)`。
