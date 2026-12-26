# AlvenXOS 项目文档

- [AlvenXOS 操作系统内核设计报告（PDF）](design-report.pdf)
- [AlvenXOS 双架构操作系统内核答辩稿（PPTX）](defense.pptx)
- [AlvenXOS 内核演示视频（MP4）](demo.mp4)

## 历史版本与实验材料

以下页码和图解对应旧版 167 页报告与 43 页答辩稿。

**[完整报告（167 页）](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf)** · [离线证据包](AlvenXOS-evidence.zip) · [预览答辩稿（43 页）](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf) · [可编辑 PPTX](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pptx)

[![设计报告封面与第 25 页的线程共享条件](assets/AlvenXOS-Design-preview.png)](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf)

报告中的 125 页源码讲解和 203 项系统调用索引链接到[代码快照 3cd4c60](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/tree/3cd4c60f1c665bcb65ccc341052efd2074377171)。这份快照的内核与[双架构实测版本 8c7db19](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/commit/8c7db1957dd056c141322cb84e442fb6de1c8753)一致。历史实验采用各自记录的源码、内核和测试盘。

## 从技术图查阅报告与答辩稿

[12 张技术图的 SVG 原件与对应页码](figures/README.md)涵盖双架构入口、任务与内存、文件读写、通信、驱动和验收。[整体架构图](figures/01.svg)见设计报告第 8 页和答辩第 5 页。

## 从报告定位实验

| 页码 | 复核问题 | 仓库记录 |
| --- | --- | --- |
| 30–31 | 周期检查与按期唤醒的七档睡眠时间有何差别？ | [周期检查](evidence/la-period.txt) · [重装保护](evidence/la-rearm.txt) · [三轮复建记录](evidence/runs.tsv) |
| 55–59 | 物理页回收后，堆占用是否也恢复？ | [回收探针及实测摘录](evidence/vm-wait.txt) · [探针源码](evidence/mm-retire/) |
| 71、127 | EXT4 范围读取与龙芯网络修正分别验证了什么？ | [12 份联调记录](evidence/integration/README.md) |
| 94、162 | 怎样从等待状态、转储和 Git 操作确认行为？ | [龙芯定向 LTP](evidence/la-ltp.txt) · [应用与转储](evidence/applications.txt) |
| 147、152–154 | 四种组合是否在重新构建后仍能跑完？ | [首批](p0/runs.tsv) · [复跑](p0/rebuild/runs.tsv) · [验收与复现](p0/README.md) |
| 163、166–167 | 如何离线检查，如何核对组件来源及授权？ | [实测附录与过程记录](appendix.md) |

[![第 31 页短睡眠测量与第 59 页压缩回收对照](assets/AlvenXOS-experiments.png)](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf)

## 离线检查

解压 [AlvenXOS-evidence.zip](AlvenXOS-evidence.zip)，进入 `AlvenXOS-evidence`，使用 Python 3.10 或更高版本执行 `python -B verify.py`。系统将 Python 3 命名为 `python3` 时使用 `python3 -B verify.py`。

程序先核对 93 项文件摘要，再复核首批验收、同宿主复跑、历史归档和校验器回归。成功时输出 `All four offline checks passed`。历史记录中的超时和失败仍按原结论保留。证据包按 `3cd4c60` 固定其输入，包内 README 记录本版 PDF 的 SHA-256。核验无需联网或第三方库。实际启动来宾另需[完整仓库、工具链和指定测试盘](p0/README.md)。

## 答辩与维护

- [答辩演示（43 页）](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf)与[可编辑 PPTX](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pptx)同版。第 7 页概括四项设计，第 8–9 页列源码目录，第 19、22、27 页分别讲解计时、管道与 EXT4 实验，第 39–41 页核对断言、进程清理与复跑。PPTX 每页含讲者备注，[图号索引](figures/README.md)列出插图在两份材料中的位置。
- [28 页讲解稿](design-brief.pdf)沿用原有章节顺序，可查阅[讲解稿正文](design-report.md)。完整报告第 10 章说明 AI 工具使用情况，第 166–167 页列出组件与许可。
- [完整报告排版源码](report/README.md)包含正文、插图、实验表和源码引用。28 页讲解稿由 [build_report.py](build_report.py) 单独生成。[上阶段 52 页原稿](history/design-report-4528038.pdf)及[历史正文](review-4528038.md)保留当时的版本说明。
- 正式标志为 N2，采用 P6 晚霞渐变。[SVG 矢量母版](assets/AlvenXOS-icon.svg)适用于排版和缩放，[透明 PNG](assets/AlvenXOS-icon.png)为 1024 × 1024 像素，供报告封面和仓库首页使用。
- [交付文件摘要](SHA256SUMS)覆盖报告、讲解稿、答辩稿、证据包、预览、技术图和图标。可在本目录执行 `sha256sum -c SHA256SUMS` 核对完整性。
