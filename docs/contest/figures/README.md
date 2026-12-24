# AlvenXOS 内核技术图

> 本页的报告和答辩页码对应历史版本。[查看当前项目文档](../README.md)

[设计报告（167 页）](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf) · [答辩稿（43 页）](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf) · [可编辑的 PowerPoint](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pptx) · [实验与复现](../README.md)

点击图名查看白底 SVG 原图。页码按 PDF 文件顺序计，答辩稿的封面为第 1 页。报告按章节展开，答辩把物理帧回收放在缺页处理之后，便于连贯讲解。

| 图号 | 主题 | 报告页 | 答辩页 | 读图重点 |
| --- | --- | ---: | ---: | --- |
| 01 | [全局架构](01.svg) | [8](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf#page=8) | [5](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf#page=5) | 以用户程序、七个内核子系统和两条平台适配路径为线索。 |
| 02 | [双架构陷入与返回](02.svg) | [105](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf#page=105) | [14](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf#page=14) | 沿同一次 clone 调用核对第 4、5 个参数的位置。 |
| 03 | [任务与共享资源](03.svg) | [25](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf#page=25) | [16](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf#page=16) | 只使用 CLONE_VM 时，父子共享什么？ |
| 04 | [短睡眠与调度](04.svg) | [30](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf#page=30) | [18](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf#page=18) | 定时器如何在下次记账前唤醒任务？ |
| 05 | [缺页与异常](05.svg) | [46](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf#page=46) | [20](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf#page=20) | RV64 何时重试原指令，何时递交信号？ |
| 06 | [文件描述符与读偏移](06.svg) | [68](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf#page=68) | [25](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf#page=25) | 同一个文件经 dup 和再次 open 后，谁从 E 开始读？ |
| 07 | [EXT4 区间读取](07.svg) | [72](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf#page=72) | [26](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf#page=26) | 比较 16 次小范围读取与整文件缓存路径。 |
| 08 | [进程间通信](08.svg) | [96](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf#page=96) | [28](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf#page=28) | 比较字节流、共享页和异步通知。 |
| 09 | [UDP 回环路径](09.svg) | [117](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf#page=117) | [32](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf#page=32) | 跟随一份发给 127.0.0.1 的数据报。 |
| 10 | [设备与中断](10.svg) | [129](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf#page=129) | [35](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf#page=35) | 对照平台总线和 UART0 的中断确认次序。 |
| 11 | [写时复制与帧回收](11.svg) | [52](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf#page=52) | [21](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf#page=21) | 管道仍固定原页时，为什么不能回收？ |
| 12 | [双架构定向验收](12.svg) | [152](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf#page=152) | [41](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/defense.pdf#page=41) | 按批次核对两次冷启动、四组用例和清场结果。 |

## 实验图的读法

- 图 04 是 B、C 两版的龙芯单核试验。上半部是理想时序，下半部为 1 ms 请求下每版 500 次采样的睡眠时长中位数。七档实测值见报告第 31 页及答辩第 19 页。
- 图 07 中的数值来自 [RV64 的 EXT4 专项](../evidence/integration/README.md)。报告第 71 页保留每次测量的原值。时间单位为虚拟毫秒。
- 图 09 展示来宾内部的 UDP 回环，发送与接收读数见[首批龙芯记录](../p0/la.txt#L585)。结果仅描述这次回环测试。
- 图 12 将[首批](../p0/runs.tsv)和[重新构建后的复跑](../p0/rebuild/runs.tsv)分开。两批各完成 152 次清场，少数后台任务由运行器终止。

## 图形来源

图形按 AlvenXOS 源码和实验记录绘制。[Anemone 的 README](https://gitlab.eduxiji.net/T2026181239910972/anemone/-/blob/main/README.md#L22) 提供了总体分层和子系统并列排布的参考。[Unicus 团队的 Kairix](https://gitlab.eduxiji.net/T2026181239910993/oskernel2026-unicus-hitsz) 提供了在设计报告和答辩中复用技术图的参考。
