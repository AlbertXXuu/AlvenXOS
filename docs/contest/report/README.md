# 重建 167 页设计报告

报告排版与[发布的 PDF](https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/blob/53a9e21e7e1be947a6a821d0198a5626a6714bd5/docs/contest/design-report.pdf)分开维护。生成命令要求一个不存在的输出文件名，避免覆盖已发布报告。阅读与离线核验不需要字体或排版依赖。

## 生成阅读副本

在完整仓库根目录使用 Python 3.12。以下命令以 Windows 为例，使用系统字体目录中的微软雅黑、Consolas 和 Arial 的常规与粗体文件。将示例路径替换为本机的 Instrument Sans 标题字体文件。

```powershell
python -m pip install reportlab==4.4.10 pypdf==6.21.4 Pillow==13.0.0
python -B docs/contest/report/build.py --display "C:/fonts/InstrumentSans.ttf" "AlvenXOS-review.pdf"
```

可用 `--fonts` 指定含 `msyh.ttc`、`msyhbd.ttc`、`consola.ttf`、`consolab.ttf`、`arial.ttf`、`arialbd.ttf` 的本地目录。字体文件不随项目分发。本次排版所用 Instrument Sans 字体文件 SHA-256 为 `816e65ffed78bddcfc37b1238f9f9496f18ac7304ee97532b32852a7392746f2`。字体版本会影响断行与字形度量。核对交付原件请使用[发布文件摘要](../SHA256SUMS)。

## 修改报告

- [contents.json](contents.json) 记录目录层级、标题和起始页。续页书签由 [build.py](build.py) 生成。
- [pages.json](pages.json) 按页保存章节名、内容、图形与代码选段。文字行各列依次为文字、横坐标、基线纵坐标、可用宽度、字号、字形和色值。坐标原点位于页面左上角，单位为 PDF 点。每个 `sample` 指定相对源码路径、行号、高亮行和节选摘要。构建时从仓库源码读取对应行，若内容与报告引用的代码快照不符，程序会指出文件并停止。
- [vector_figures.py](vector_figures.py) 将 [01.svg 至 12.svg](../figures/) 绘制为 PDF 矢量图，图内文字使用报告字体并可搜索。请保留这 12 个独立文件。图号依次对应报告第 8、105、25、30、46、68、72、96、117、129、52、152 页。更换配图时检查图内数值、描述符编号与正文是否一致，并检查放大后的文字、箭头和源码行号链接。
- [build.py](build.py) 负责封面、图形、代码着色、逐页讲解、数据表和可点击链接。实验页使用[随文记录](../evidence/)与[历史稿](../review-4528038.md)，封面读取[正式图标](../assets/AlvenXOS-icon.png)。更改实测版本时需同步检查源码链接、页码和数据来源。
- 对交付版的复核覆盖 167 页绘制内容、205 个书签以及 6,278 个链接。更新报告后需重新检查页面、目录、跳转与实验表，再更新配套证据包中的报告摘要。旧版 28 页讲解稿仍使用上一级目录中的 [build_report.py](../build_report.py)。
