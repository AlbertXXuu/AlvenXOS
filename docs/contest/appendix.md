# AlvenXOS 设计附录与证据索引

[返回内核设计正文](design-report.md) · [查看批次清单](evidence/runs.tsv) · [离线复核程序](verify_evidence.py)

## 8. 华东区域赛交付与工程过程

### 8.1 内核实现方向的交付与查验

[华东区域赛 OS 原理赛道公告](https://course.educg.net/pages/contest/contest.jsp?contestCID=0&contestID=PC8qM6iMTU0&my=false)第四节列明，**2026 年 12 月 24 日截止提交现阶段作品**。按《2026 全国大学生计算机系统能力大赛操作系统设计赛华东区域赛技术方案》（文件名后缀 1010，第 3–5 页），本队选择 OS 原理赛道的内核实现方向。通过指定托管平台的 GitLab 项目链接交件，代码与文档按赛方要求公开。下表给出项目内的查验顺序。

| 交付内容 | 在收件版本中查什么 |
|---|---|
| 完整工程与环境 | 从[工程说明](../../README.md)进入带注释的 `arceos/` 和 `compat/` 源码、[构建目标](../../Makefile)、[编译脚本](../../compat/tools/build_runner.sh)与环境文件。第 6.2 节列出工具、原盘和构建步骤，现有容器与实测模拟器的版本差异见第 8.3 节。 |
| 设计文档 | 打开 `docs/contest/design-report.md` 或同目录 PDF。第 1 章给出演示，第 2–4 章说明模块与取舍，第 5–6 章核对功能和性能，第 7 章对照基础版本及本队增量。 |
| 过程性材料 | 按下方索引打开阶段记录、[代码历史](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commits/ec337ec65654613f74b878e4ce6de443497b25e6)、[批次清单](evidence/runs.tsv)及其对应的串口。核实失败如何影响后续修改。 |

**从评委看到的入口核对。** 本稿所在分支为 `docs/alvenxos-national-design`。[现有项目](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499)的默认 `main` 在 D 没有 `docs/contest/`。[华东赛初稿 3bc8973](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/tree/3bc8973ddd2b5059d554612266efcba4288d5ef6/docs/contest)保留首次交叉评审时的材料。12 月 20 日，使用现有项目账号能克隆该分支，匿名读取 Git 引用时服务端要求身份验证。评委账号的实际可见性及平台收件情况待核。组长须核对本队在华东赛题页获配的仓库、提交入口和实际收件版本。以不带维护者权限、符合作品可见性要求的访问方式，从登记的项目链接进入，记录落到的分支与完整提交号。依次检查首页链接、源码与构建环境、PDF、复核脚本、串口和过程记录均可读，再对照平台回执。从该入口下载阅读版，与收件提交中的 PDF 分别计算 SHA-256 并比对。保留项目链接、收件提交号、下载摘要与核验时间。PDF 内的正文链接固定在排版前的提交，核验阅读版应使用收件提交。

**来源与许可。** 方案第 1 页要求首版包含并标明所依据的作品，在复制处标注代码和文档来源，设计文档及答辩 PPT 分章交代基础版本、使用目的、授权与增量。源码应遵循开源协议，作品文档要求 [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/)。第 7 章记录已识别的组件及仓内位置。首版标注完整性、项目整体许可、文档授权和成员确认仍待核实。

**参考权重。** 方案第 2–3 页列出代码 30%、文档 30%、教学 10%、工程规范 10%、现场演示与答辩 20%。工程规范涵盖文档撰写和代码注释。第 1.2 节可在课堂上离线回放，现场新运行另按第 6.2 节准备。

#### 从第一次运行到双架构复核

| 阶段 | 能回查的变化与未决问题 |
|---|---|
| 11 月 25 日，起点 `32cff5e` | [当日进展](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/3f5003c3a89a2277bc477f742595110aa29673b8/docs/DAILY_PROGRESS.md#L5-14)记录 RV64 glibc 基础组两次各 32/32，也记下管道退出释放 30 秒超时和 cyclictest 宿主 124。[当时的分工](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/3f5003c3a89a2277bc477f742595110aa29673b8/docs/TEAM_ROLES.md#L7-18)只用于理解起步阶段。当前职责见第 7 章，空白模板不计为实测。 |
| 合并内存与 I/O | [集成说明 e3040ac](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/e3040ac016e6d48212b91a4075ebac7e24c22c6b)列出两份输入快照和管道退出时先读到 EOF、随后回收一次的记录。该阶段 basic-glibc 为 31/32，不能沿用前次满项结果。 |
| 等待与转储 | [等待事件 ee1184f](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/ee1184ff25bd127e8785c832f7b2233d45c35c78)让普通退出可见。[RV64 转储 f879a59](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/f879a59b705a8742f7f39e37cd5b333b6dee7e8d)和[龙芯适配 5be8c3c](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/5be8c3c948d458de29b6909b8790e4f0b56e2e5e)分别处理两种目标的转储。 |
| 组合与回归 | [A 到 D](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/compare/7a031a63638fe072be8279698ebf1f875c5a91f3...ec337ec65654613f74b878e4ce6de443497b25e6)串联制盘、龙芯转储和定时修订。第 9.2 节把 C 的超时、重装后成功与 D 的定向回归分别列出。 |

### 8.2 AI 工具使用记录

| 环节 | 工具、交互与成果 | 复核状态 |
|---|---|---|
| 工程与验证 | 前期 Codex 项目会话按团队指令参与合并候选准备、运行入口适配、QEMU 诊断、定时器试验和回执汇总。本文以 Git 差异、原串口和散列核对结果 | 各人补当时实际模型、日期、输入输出、采纳的文件与改动、人工检查和完整交互存档。历史模型未确认的条目暂留空 |
| 前一版设计稿 | OpenAI Codex，基于 GPT-6。团队委托阅读往届国赛设计，围绕本项目两条运行链撰稿并仅提交文档分支。反馈要求优先采用 GitLab 原件，发布后对齐 `ec337ec`。据此完成架构图、源码追踪、实测对照表、复现步骤和来源清单 | 文档撰写沿用既有试验数据。组长及模块负责人待复核技术表述、署名及许可。此表为交互摘要，原会话需另行保留 |
| 华东赛复核 | DeepSeek Harness 只读审阅交付要求、教学演示和证据链。Codex 交叉核对方案、源码和独立反例，修订文档及离线校验，重排 PDF | 补充版本错标和实物缺失检查。首稿以既有数据核对，后续在 D 上独立复建龙芯定向内核、用同一份内核冷启动三轮，见第 6.2 节。各成员实际采纳情况待确认 |

图示依据本队源码及第 3.6、6.1 节的实测表。团队要求从大赛侧栏的优秀作品中参考图文组织方法，并用代码生成图片。OpenAI Codex（基于 GPT-6）据此编写绘图程序、先生成四张 PNG。独审后按团队委托追查系统调用、内存、调度与 I/O 实现，新增十幅图，修订验收命令，整理脱敏串口并用历史正反例复核检查程序。按评审需要编排本地 PDF，核对图表、书签和长散列。按团队反馈，插图采用 AlvenX 图表色板，保留线型与标记形状以区分数据系列。[首批四图](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/8ad1bd3b1ad88fdade3f14ca907bcdafc691bd9f)和[扩展图组](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/5cb6a8632c52411f36dfe7f9558ed9daa0f4c892)可按第 6.3 节重新生成。

首轮修订后的复审沿用相同的审查标准。Codex 复现了混入异架构串口和重复子断言的误收，随后修订验证程序与图 1，补充页表降权的失败路径及进程换装的待验条件。以原龙芯串口为正例，逐次改变架构、选集、退出、清场或子判据的 25 个反例均被拒绝。还从原输入重建两份复合盘，与留存盘逐字节比对，并复算两张性能表。以上为宿主侧复核，未增加来宾运行样本。

后续独审要求复核判分标记、配对结果和网络对照。Codex 用原脚本回放三种格式反例，补入可执行回归测试，加入历史内存探针的失败与延后采样，并用原盘 ELF 的调试信息校对龙芯停点。还核对了中断记录和监视器采样时刻，从本队诊断目录整理出两份内存探针的复建输入，重新编译比对 ELF。新增内容沿用各自的运行版本与责任人。团队仍需核对个人采纳范围。

团队保留工具使用记录，按实际采纳的文件和改动逐项核对。三人分别补充历史交互与人工检查记录，未确认的部分保持待核。

### 8.3 内部复验与交付分工

下表前三项是团队技术复验计划。龙芯网络及双架构、双 libc 四种组合的整盘结果限制本文能报告的范围，赛方收件要求见第 8.1 节。

| 优先级 | 负责人 | 可验收的交付 |
|---|---|---|
| 优先复验 | 陈星宇、AlbertXXuu | 在同一龙芯网络负载对齐 UDP 收发、定时 IRQ、watchdog 唤醒和队列调度，分别取得双目录五项结果、组尾、清场与宿主退出。保留原时限及失败日志 |
| 优先复验 | AlbertXXuu | D 的双架构、双 libc 四种组合整盘记录，单列 RV64 TCP_CRR、libctest、UnixBench 和 pipe。核对 [tools/Dockerfile](../../tools/Dockerfile) 的 QEMU 7.0.0 和 [arceos/Dockerfile](../../arceos/Dockerfile) 的 9.2.4 与实测 10.0.2 的差异，补可复建镜像摘要 |
| 待验证 | 内存负责人、陈星宇 | 同限额回收压力及校验、多核定时迁移、真实板卡启动、外设和长稳记录。说明 CPU 数、时钟源、运行时间与失败条件 |
| 提交前 | 三人，组长汇总 | 确认指定项目及收件 SHA，核验代码、文档和过程材料的访问，留存回执。补个人增量、来源与授权、AI 使用记录 |

### 8.4 国赛优秀作品的参考范围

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

## 9. 实测输入索引

以下为队内原始记录的定位信息。表中内核和盘散列均为 SHA-256。原盘、内核、开发入口差异与原始日志存放在队内证据目录，未随本 Markdown 上传。审阅时按批次目录和文件名索取，避免把本机绝对路径当作队友可访问的链接。默认构建产物用于核对构建，专项结果只对应下表指定的实跑内核。

### 9.1 盘与构建标识

| 盘 | 内容 | SHA-256 |
|---|---|---|
| RV | RV64 竞赛复合盘 | `d6cc78e723533edacdf09e3133bebdd97e0c763c00bd57547daa0b8b4549a7ed` |
| LA | 龙芯竞赛复合盘 | `9b6ad5b4faa5f19313fac5d029f1ba6289252206568068e62d5b1c1cd6c2bbf7` |
| Git | RV64 Git 开发用 EXT4 | `61a5a58565ca554a280c649383ffed3a1ee12afebd36827bffd9785814bd366f` |
| UB | RV64 UnixBench 受控开发盘 | `da8dbcd70bb4131a2b7557c00614f73ec7083f8de06ad9f2f477fa56d073c865` |

**复合盘。** [合盘程序](compose_media.py)按 512 字节扇区建立 MBR。第一个分区起点为 2048，长度 8388608 个扇区。第二个分区从 8390656 开始，长度 32768 个扇区，末尾另留 2048 个扇区。FAT16 由本队生成，含 `PROBE.TXT`。从 RV64 裸盘和龙芯 `.img.xz` 分别生成的两份镜像均为 4,313,841,664 字节，与原始验收复合盘逐字节相同。

**模拟器。** 本批使用 `zhouzhouyi/os-contest:20260510` 中提取的 QEMU 10.0.2 目录。下表给出压缩层及实际文件的 SHA-256。固件清单以 `share/qemu` 为相对路径起点，按文件名在 C 区域设置下排序，含 115 条。可用第 6.2 节的命令复算。压缩层的摘要只标识该层，整套容器环境仍待重建。第 6.2 节给出了从注册表按固定摘要取得这一层的命令。

| 环境或分区 | SHA-256 |
|---|---|
| RV64 裸 EXT4 | `95973543db6b84a9a5e70f30da466ce292867aff5b689fb14c88dc9406e378b8` |
| 龙芯裸 EXT4 | `1aa79d03cf41e2a80ae4ed43771101c1e67ec8db41c3c20b77792fe6b1b85b50` |
| 共享 FAT16 种子 | `b41447cd780e4975bd1ac757b2814dc250497f758fc48bbf6a61b939c854e50b` |
| QEMU 压缩层 | `15e61e364604694da555563116de5db0d3c9dc064cadfc8d6e74fea0f97662ec` |
| qemu-system-riscv64 | `cb5c61ec284315e9d818c6f7d7a2dee5c60f74b4df3f454dd43cf8ae326b2d81` |
| qemu-system-loongarch64 | `6b29dbaf7b6166a2b7be640d22a96f850f3cc4f2ab56ec1f99cc83a4c137e1bb` |
| 固件清单 | `c5016e96c4d62c27c81f14c48b40df3b4c1e4afc90a270d60eaaef379fe2669c` |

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

**完整串口与脱敏文本。** [17 批清单](evidence/runs.tsv)分别记录原始 `serial.log` 的字节散列 `raw_serial_sha256` 和随文发布的 `text_sha256`。原串口用 UTF-8 解码，无效字节用替换字符表示。去掉 ANSI SGR 颜色序列与全部回车符，按换行逐行去掉右侧空白，去掉全文首尾空白并在末尾保留一个 LF。把主机路径 `/home/用户名/work/第一级目录` 替换成 `<WORK>`，再以 UTF-8、LF 保存。按此过程从原件重算，17 份文本的摘要全部相符。取得原始记录后，在对应目录执行 `sha256sum serial.log`，与清单同一行的 `raw_serial_sha256` 比对。只有随文文本时，可重算的是 `text_sha256`。

**专项摘录。** [摘录清单](evidence/excerpts.tsv)单独登记三份文本及其来源数。[应用与转储](evidence/applications.txt)取自 5 份串口，依次对应下表 A 的 Git、UnixBench 原盘及开发盘、整盘和龙芯浮点探针。[内存与等待](evidence/vm-wait.txt)取自第 9.3 节的 2 份锁页、4 份等待和 2 份退出回收记录。[定时停点](evidence/timer-stop.txt)取自同一 C 初版内核的中断和寄存器两次短采样，时间轴各自从启动算起。各段注明相应的原始串口 SHA-256。摘录能定位断言，完整执行次序与未摘录行仍需原件核对。

表中 28 个运行目录均核对过 `input.sha256` 和 `output.sha256`，每批前后一致。退出列是宿主退出码。先在对应批次中读取 `serial.log`、`host-status.txt` 和实际命令，再核对逐例报告。批次根目录按队内证据根目录相对定位。

| 代码与用途 | 盘 | 内核 SHA-256 | 退出 | 目录标识 |
|---|---|---|---:|---|
| D · RV64 basic | RV | `13fca3f3f156cd0219309ec56482b75d25a7fc265dac34fbe20e68eea4750c8d` | 0 | `发布/runs/check-dual-riscv64.vDxu4ZO2` |
| D · 龙芯 basic | LA | `9b0f24700519067428f93114749752ca61db4f151e54f5324459f39aac09a796` | 0 | `发布/runs/check-dual-loongarch64.ogCag27s` |
| D · RV64 五项及网络 | RV | `efea20af84d390d842c07f0a467586cec39da493328f60451f2708722393574c` | 0 | `发布/rv-ltp-net/run` |
| D · 龙芯五项 | LA | `bc3c58568423de2a5bf5d22e8db122d1ba2772814574834a8e6b3aca7767ee5f` | 0 | `发布/la-ltp/run` |
| D · 龙芯五项复建 1 | LA | `5d9af459902d37218bef9c8d83f91a421535346019ad1e55d3fc8cc0bb7f05ba` | 0 | `复建/run` |
| D · 龙芯五项复建 2 | LA | `5d9af459902d37218bef9c8d83f91a421535346019ad1e55d3fc8cc0bb7f05ba` | 0 | `复建/run2` |
| D · 龙芯五项复建 3 | LA | `5d9af459902d37218bef9c8d83f91a421535346019ad1e55d3fc8cc0bb7f05ba` | 0 | `复建/run3` |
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

- 复建目录为 `alvenxos-east-replay-3bc8973-mxvajgfe`，分别查 `run`、`run2`、`run3` 中的 `command.txt` 获取 QEMU 参数
- 发布目录为 `alvenxos-release-7a031a6.pXoFid47`
- 组合目录为 `alvenxos-joint-7a031a6.rMi2ALfk`
- 基础目录为 `alvenxos-dual-basic-20261216-7a031a6.BxMLOTyA`
- 整盘目录为 `alvenxos-rv64-full-20261216-7a031a6.XLW4yK6P/7a031a63638fe072be8279698ebf1f875c5a91f3`
- 脚本目录为 `alvenxos-unixbench-20261216-7a031a6.o6yPShpj`
- 转储目录为 `alvenxos-la-core-7a031a6.tuzm29bJ`

C 初版的两次诊断采样另存于组合目录下的 `loongarch-deadline-musl/irq-sample` 与 `loongarch-deadline-musl/register-sample`。采样按预设时间结束，不覆盖 260 秒宿主超时的原记录。

**如何区分两次取样。** 两次均沿用 C 初版内核、QEMU 10.0.2、龙芯复合盘快照、1 核和 1 GiB。各自以启动为零点，以串口第 139 行出现 `setitimer01.c:110` 设置成功为锚点。[采样摘录](evidence/timer-stop.txt)保存了两个时间轴。第 139 行指原始串口，随文文本去掉首部空白后行号可能不同。

- **中断追踪。** 关闭 monitor，增加 `-d int -D trace.pipe`，由宿主接收并保存 `exceptions.log`。0.3489 秒出现锚点，到 15.9870 秒末次记录，串口均为 139 行。按字面串 `vector = 11 `（末尾含空格）计数，始终为 32。另有 532 条 `exception: 11 (Syscall)`，它们是系统调用异常，未计入定时中断。该次诊断上限为 16 秒。
- **寄存器取样。** 另一次启动使用进程私有 Unix 套接字作为 QEMU HMP 控制台。0.3236 秒出现锚点，1.3240 秒和 5.3249 秒分别发出 `info registers`，即锚点后约 1 秒和 5 秒。读取 PC、通用寄存器、CRMD、ECFG、ESTAT、TCFG 和 TVAL。这两次短采样和原 260 秒超时分开留证。

**从 PC 复查用户态位置。** 取第 9.1 节的龙芯裸 EXT4，只读提取程序。将 `LA_EXT4` 指向解压后的裸盘。下列命令需要 `debugfs`、GNU binutils 和带 LoongArch 后端的 LLVM 工具。ELF 的 SHA-256 应为 `f27b922b564f340628f999cfe04367f0c562072aff8e3d13252903d477f99538`。符号表给出 `sigcnt` 位于 `0x120038c28`。调试行号对应 LTP 20240524 的 `verify_setitimer` 第 112 行。

```bash
set -euo pipefail
elf=$(mktemp)
debugfs -R 'cat /musl/ltp/testcases/bin/setitimer01' "${LA_EXT4:?}" >"$elf"
sha256sum "$elf"
readelf -Ws "$elf" | grep -w sigcnt
addr2line -e "$elf" -afi 0x120004b00
llvm-objdump -d --start-address=0x120004afc --stop-address=0x120004b08 "$elf"
```

### 9.3 历史故障与性能对照

#### 等待事件

本次对照的内核 SHA-256 如下。原档目录为 `rv64-score-evidence-20261203/<完整提交>/<libc>/<批次>/`，按上表定位。

| 版本 | 目录 | 内核 SHA-256 |
|---|---|---|
| `141fddc` | glibc | `d859f921f997d586ae4e53990f9d0d2c00c5e3236323e9f14e6a96cce1c6ccd1` |
| `141fddc` | musl | `405cbbfba7abffe9cd4255e77da425f1beb14b8d0cf2e146cdfbb99fc163df0b` |
| `ee1184f` | glibc | `6599e37e5690e6ac6bec6800af57bd4bf0b448608dc8874737245e6d7187938b` |
| `ee1184f` | musl | `f32d1d2adcf221651040f9d6f7b067e6a32f05b6d89927f9fe5c8f0e475709ca` |

#### 退出时的内存回收

[严格探针和扩展采样](evidence/vm-wait.txt#L166)取自 `alvenxos-rv64-mm-retire-review-evidence` 下的 `heap` 与 `heap-settled`。两次使用 `5712cb10a7abcddc0fd71e87857a1fbdfd74b7d4` 的同一内核，下列散列和两份探针的源码、ELF、串口散列可在摘录中对应。每次使用 32 MiB EXT4 开发盘、默认 BIOS、VirtIO MMIO、快照，宿主上限 75 秒。QEMU 小版本未随这两次命令保存。

| 回收专项 | SHA-256 |
|---|---|
| 内核 | `8cf106faf93c3e38aa3a8ca799c11a92765081a4fec96c2ee361e3704e43e4a1` |
| 严格探针盘 | `6497e3ba72689c8c17acea49cc694320b76b417f88f5c08fd674f207160901ee` |
| 扩展采样盘 | `dc038d2365cd42fb9be128c8a886c4d19fbdee2bf2c054d66ebb46cdfd075777` |

**重建两份来宾探针。** [扩展采样源码](evidence/mm-retire/probe.c)、[系统调用封装](evidence/mm-retire/raw.h)、[换装辅助程序](evidence/mm-retire/helper.c)和[还原严格判据的差异](evidence/mm-retire/strict.patch)来自本项目该批诊断目录。它们是 RV64 独立测试输入，使用直接 `ecall`，不计入原盘 LTP。以下命令从文档分支仓库根目录运行，在新目录中生成两份探针，保留原文件。

```bash
set -euo pipefail
src="$PWD/docs/contest/evidence/mm-retire"
out=$(mktemp -d)
cp "$src"/{raw.h,helper.c,probe.c} "$out/"
(
    cd "$out"
    flags=(-ffreestanding -fno-stack-protector -fno-pie -nostdlib -static -Wall -Wextra -Werror -O2)
    riscv64-linux-gnu-gcc "${flags[@]}" -o mm_exec_helper helper.c
    riscv64-linux-gnu-gcc "${flags[@]}" -o mm_retire.settled probe.c
    patch -p0 < "$src/strict.patch"
    riscv64-linux-gnu-gcc "${flags[@]}" -o mm_retire.strict probe.c
    sha256sum mm_exec_helper mm_retire.settled mm_retire.strict
)
```

本次用交叉 GCC 13.3.0、GNU ld 2.42 在空的临时目录编译。两份 `mm_retire` 和两盘共用的 `mm_exec_helper` 均与留存 ELF 逐字节相同。命令中先生成扩展版，再应用差异还原严格版，这是复建顺序，历史运行先后相反。核对输出时分别对应摘录中的 `heap-settled` 与 `heap`。

重跑来宾需要另取第 9.3 节指明的历史提交，用 `ALVENX_TEST_ABI=glibc`、`ALVENX_TEST_SUITES=ltp`、`ALVENX_LTP_CASES=mm_retire:60` 和 `ALVENX_TEST_TRACE=0` 构建 `kernel-rv`。各盘的 `/glibc/ltp/testcases/bin/` 内放对应探针并命名为 `mm_retire`，辅助程序名为 `mm_exec_helper`，另需原来的 `/glibc/busybox`。重新制作文件系统后应记录新盘摘要。本轮只重建测试 ELF，来宾结论沿用历史记录。

#### 锁页迁移

现存串口位于 `rv64-locked-move-evidence` 的 `baseline`、`cross`、`guards/cross` 和 `stock` 子目录，各有 `input.sha256` 和 `host-status.txt`。探针及 Linux 参考记录归入 `rv64-vmsplice-evidence/integrated-ad5ab03/cross`。这组实验的 QEMU 小版本还需核实。

| 历史专项输入 | SHA-256 |
|---|---|
| 静态探针 vm_lock | `7381fcd10cb34248b0de9f938dff8cea7adc7602b0ec77ca2a22518d0a35e876` |
| 两版共用开发盘 | `4397f9043a73055ab13ea36aa343425ae9ade21dd1c4c017994b4a28e6f4d44b` |
| 父提交诊断核 | `8726cde9175036f4ed79261e806c345859e56b5acbaa9955be54f29c022c141d` |
| 修复版诊断核 | `95866edc6a172431fe31692a9380de43140444e4e1600ca1b48c0bea2b91fa59` |
| 修复版负例盘 | `cd9669e59dcc05f9ed040dc0ad8f224dd52cc9015bd6fa6137612c541b8923bc` |
| 修复版原盘专项核 | `3c70007cafaaa6d08be2cf8d39e1dd7c7290d40cbce4905b187f0ab0c5800089` |
| RV64 原复合盘 | `d6cc78e723533edacdf09e3133bebdd97e0c763c00bd57547daa0b8b4549a7ed` |

#### 判分脚本与小文件读取

队内目录 `alvenxos-rv64-io-followup-evidence-20261204` 的 `iozone-repeated-summary.json` 保存逐项输入。按 `baseline-iozone`、`candidate-iozone` 下的 `run-1` 和 `run-2` 查询 `serial.log`、`qemu-effective-argv.txt`、`context.txt` 与 `input.sha256`。原盘沿用第 9 节 RV 复合盘，以下给出专项内核 SHA-256。

| 批次 | 优化前 e4dbb43 | 优化后 0efbdc4 |
|---|---|---|
| iozone | `be231479b08465ec44f1c700ec0f3182c231d650c2d521426b8236975fbd4384` | `866886fcf485392755c6364c4a56b53e64de22e4890d977664d48df5f81b6644` |
| probe | `762aec1f176e24521a40e5ef30ae36458a46779128e088084ac266b9c6aedc1d` | `b015e3184032c98ca61d47cacd0e861610e5b07eb890eeea0225dcbb99ff28b4` |
| candidate-read-ltp | 未在本批运行 | `cdd308efa4f6ed4e2389c5cb92401f2d925f1166c68f4d825bf7f1119dd6a7fb` |

正文 6.2 节的 glibc LTP 判分器取自 [autotest 的固定提交](https://github.com/oscomp/autotest-for-oskernel/blob/d1bb3a3c4b27274e196a2648518525c1a304e339/kernel/judge/judge_ltp-glibc.py)。本地文件 SHA-256 为 `12d06822d399c0ccd5c460a09e07b8aec00a6990864bd3ea10e1ce8ff7904347`。输入截取第一组 `ltp-glibc` 的起止标记之间的文本，按返回数组长度统计用例，累加 `score` 字段。此回放没有调用线上评测。

两次 probe 单独使用读边界镜像 `3236cf9af3282bd9fbe9ddf21c543688756d7997e275774872f31d4de9443f0e`。iozone 判分脚本 SHA-256 为 `889a637f053b12a91bf4429b96442efb3d5dc25170ae1377f0443785f9f63807`。
