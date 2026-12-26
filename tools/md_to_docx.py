#!/usr/bin/env python3
"""把 `docs/kernel-internals.md` 转成 Word（.docx），**零依赖**。

不装 pandoc、不装 python-docx：直接拼 WordprocessingML（.docx 就是一堆
XML 的 zip）。解析的 Markdown 子集正好是 `tools/gen_kernel_doc.py` 会产出的那部分：

  * `#`/`##`/`###`/`####` 标题（映射到 Word 的 Title / Heading 1..3）
  * ``` 围栏代码块（等宽字体 + 灰底 + 保留空格，不跨页断行）
  * `| a | b |` 表格（第二行 `|---|` 分隔，单元格内可用 `\\|`）
  * `-`/`*` 无序列表、`1.` 有序列表（两空格缩进的嵌套列表）
  * `>` 引用块（灰色左边框）
  * 行内 `` `code` ``、`**粗体**`、`*斜体*`、`[文字](链接)`

用法：
    python3 tools/md_to_docx.py docs/kernel-internals.md docs/kernel-internals.docx

字体：正文用微软雅黑，代码块用 NSimSun/新宋体（中英文都等宽），这样框图在
Word 里也能对齐；A4 页面、2 cm 页边距、页脚居中页码。
"""

import os
import re
import sys
import zipfile

# ---------------------------------------------------------------- 常量 ----

PAGE_W, PAGE_H = 11906, 16838          # A4，单位 twip（1/20 pt）
MARGIN_LR, MARGIN_TB = 1134, 1247      # 2.0 cm / 2.2 cm

BODY_LATIN, BODY_EA = "Segoe UI", "微软雅黑"
MONO_LATIN, MONO_EA = "NSimSun", "新宋体"
MONO_HALF_PT = 17                      # 8.5 pt（w:sz 单位是半磅）
BODY_HALF_PT = 21                      # 10.5 pt

CODE_SHADE, HEAD_SHADE, QUOTE_COLOR = "F4F4F4", "E8EEF7", "9DB3D1"
INLINE_CODE_COLOR, LINK_COLOR = "B03060", "1F4E79"


def esc(text):
    """XML 转义，并剔除 XML 1.0 不允许的控制字符。"""
    cleaned = "".join(ch for ch in text
                      if ch in "\t\n" or 0x20 <= ord(ch) <= 0x10FFFF
                      and not 0x7F <= ord(ch) <= 0x9F)
    return (cleaned.replace("&", "&amp;").replace("<", "&lt;")
            .replace(">", "&gt;"))


def rpr(latin=BODY_LATIN, east_asia=BODY_EA, half_pt=BODY_HALF_PT,
        bold=False, italic=False, color=None):
    """一个 run 的字符格式。"""
    parts = ['<w:rFonts w:ascii="%s" w:hAnsi="%s" w:cs="%s" w:eastAsia="%s"/>'
             % (latin, latin, latin, east_asia)]
    if bold:
        parts.append("<w:b/><w:bCs/>")
    if italic:
        parts.append("<w:i/><w:iCs/>")
    if color:
        parts.append('<w:color w:val="%s"/>' % color)
    parts.append('<w:sz w:val="%d"/><w:szCs w:val="%d"/>' % (half_pt, half_pt))
    return "<w:rPr>%s</w:rPr>" % "".join(parts)


def run(text, **fmt):
    """一个 run：保留空格（xml:space=preserve），换行转 <w:br/>。"""
    pieces = text.split("\n")
    body = []
    for index, piece in enumerate(pieces):
        if index:
            body.append("<w:br/>")
        body.append('<w:t xml:space="preserve">%s</w:t>' % esc(piece))
    return "<w:r>%s%s</w:r>" % (rpr(**fmt), "".join(body))


def ppr(style=None, align=None, before=0, after=0, line=None, left=None,
        hanging=None, shade_color=None, border_color=None, keep_next=False,
        outline=None):
    """段落格式。before/after/line/left/hanging 均以 twip 为单位。"""
    parts = []
    if style:
        parts.append('<w:pStyle w:val="%s"/>' % style)
    if keep_next:
        parts.append("<w:keepNext/><w:keepLines/>")
    if shade_color:
        parts.append('<w:shd w:val="clear" w:color="auto" w:fill="%s"/>' % shade_color)
    if border_color:
        parts.append('<w:pBdr><w:bottom w:val="single" w:sz="6" w:space="2" '
                     'w:color="%s"/></w:pBdr>' % border_color)
    spacing = ' w:before="%d" w:after="%d"' % (before, after)
    if line:
        spacing += ' w:line="%d" w:lineRule="exact"' % line
    parts.append("<w:spacing%s/>" % spacing)
    if left is not None or hanging is not None:
        parts.append('<w:ind w:left="%d" w:hanging="%d"/>' % (left or 0, hanging or 0))
    if outline is not None:
        parts.append('<w:outlineLvl w:val="%d"/>' % outline)
    if align:
        parts.append('<w:jc w:val="%s"/>' % align)
    return "<w:pPr>%s</w:pPr>" % "".join(parts)


def para(runs, **fmt):
    if isinstance(runs, str):
        runs = [runs]
    return "<w:p>%s%s</w:p>" % (ppr(**fmt), "".join(runs))


# ---------------------------------------------------------------- 行内解析 ----

INLINE_RE = re.compile(
    r"(\*\*.+?\*\*|`[^`]+`|(?<![\w*])\*(?![\s*])[^*\n]+\*(?![\w*])|\[[^\]]+\]\([^)]+\))")
LINK_RE = re.compile(r"\[([^\]]+)\]\(([^)]+)\)")


def inline_runs(text, half_pt=BODY_HALF_PT, bold=False):
    """把一行 Markdown 行内文本变成若干 run。"""
    runs, pos = [], 0
    for match in INLINE_RE.finditer(text):
        if match.start() > pos:
            runs.append(run(text[pos:match.start()], half_pt=half_pt, bold=bold))
        token = match.group(0)
        if token.startswith("**"):
            runs.append(run(token[2:-2], half_pt=half_pt, bold=True))
        elif token.startswith("`"):
            runs.append(run(token[1:-1], latin=MONO_LATIN, east_asia=MONO_EA,
                            half_pt=max(half_pt - 1, 12), bold=bold,
                            color=INLINE_CODE_COLOR))
        elif token.startswith("["):
            label, url = LINK_RE.match(token).groups()
            runs.append(run(label, half_pt=half_pt, bold=bold, color=LINK_COLOR))
            if url != label:
                runs.append(run(" (%s)" % url, half_pt=half_pt - 2, color="606060"))
        else:
            runs.append(run(token[1:-1], half_pt=half_pt, bold=bold, italic=True))
        pos = match.end()
    if pos < len(text):
        runs.append(run(text[pos:], half_pt=half_pt, bold=bold))
    return runs


# ---------------------------------------------------------------- 块级构造 ----

def heading_xml(level, text):
    style = {1: "Title", 2: "Heading1", 3: "Heading2"}.get(level, "Heading3")
    size = {1: 40, 2: 32, 3: 27}.get(level, 22)
    if level == 1:
        return para(inline_runs(text, half_pt=size, bold=True),
                    style=style, align="center", before=0, after=160, outline=0)
    return para(inline_runs(text, half_pt=size, bold=True), style=style,
                before=300 if level == 2 else 200, after=120 if level == 2 else 80,
                border_color=QUOTE_COLOR if level == 2 else None,
                keep_next=True, outline=level - 1)


def code_block_xml(lines):
    if not lines:
        lines = [""]
    out = []
    for index, line in enumerate(lines):
        last = index == len(lines) - 1
        out.append(para(run(line or " ", latin=MONO_LATIN, east_asia=MONO_EA,
                            half_pt=MONO_HALF_PT),
                        before=0, after=120 if last else 0,
                        line=MONO_HALF_PT + 4, left=142,
                        shade_color=CODE_SHADE, keep_next=not last))
    return "".join(out)


def cell_xml(text, width, header=False):
    shade = ('<w:shd w:val="clear" w:color="auto" w:fill="%s"/>' % HEAD_SHADE
             if header else "")
    return ('<w:tc><w:tcPr><w:tcW w:w="%d" w:type="dxa"/>%s'
            '<w:vAlign w:val="center"/></w:tcPr>%s</w:tc>'
            % (width, shade,
               para(inline_runs(text, half_pt=19, bold=header),
                    before=20, after=20)))


def table_xml(rows, total_width):
    columns = max(len(row) for row in rows)
    width = total_width // columns
    grid = "".join('<w:gridCol w:w="%d"/>' % width for _ in range(columns))
    borders = ('<w:tblBorders>' + "".join(
        '<w:%s w:val="single" w:sz="4" w:space="0" w:color="A6A6A6"/>' % side
        for side in ("top", "left", "bottom", "right", "insideH", "insideV"))
        + "</w:tblBorders>")
    body = []
    for index, row in enumerate(rows):
        cells = "".join(cell_xml(row[col] if col < len(row) else "", width, index == 0)
                        for col in range(columns))
        body.append("<w:tr>%s%s</w:tr>" % ("<w:trPr><w:tblHeader/></w:trPr>" if index == 0 else "", cells))
    return ('<w:tbl><w:tblPr><w:tblW w:w="%d" w:type="dxa"/>%s'
            '<w:tblLayout w:type="fixed"/></w:tblPr><w:tblGrid>%s</w:tblGrid>%s</w:tbl>'
            % (total_width, borders, grid, "".join(body))) + para("", before=0, after=60)


def body_paragraph_xml(text):
    return para(inline_runs(text), before=0, after=120)


def quote_xml(text):
    paragraph = para(inline_runs(text, half_pt=20), before=40, after=120, left=340)
    border = ('<w:pBdr><w:left w:val="single" w:sz="18" w:space="8" '
              'w:color="%s"/></w:pBdr>' % QUOTE_COLOR)
    return paragraph.replace("<w:pPr>", "<w:pPr>" + border, 1)


LIST_RE = re.compile(r"^(\s*)([-*+]|\d+[.)])\s+(.*)$")


def list_item_xml(indent, marker, text):
    level = len(indent) // 2
    bullet = "\u2022" if marker in "-*+" else marker
    runs = [run(bullet + " ", bold=True)] + inline_runs(text)
    return para(runs, before=0, after=60, left=426 + 397 * level, hanging=255)


# ---------------------------------------------------------------- 打包 ----

STYLES_XML = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:docDefaults><w:rPrDefault><w:rPr>
<w:rFonts w:ascii="{latin}" w:hAnsi="{latin}" w:cs="{latin}" w:eastAsia="{ea}"/>
<w:sz w:val="{sz}"/><w:szCs w:val="{sz}"/></w:rPr></w:rPrDefault>
<w:pPrDefault><w:pPr><w:spacing w:after="120"/></w:pPr></w:pPrDefault></w:docDefaults>
<w:style w:type="paragraph" w:default="1" w:styleId="Normal">
<w:name w:val="Normal"/><w:qFormat/></w:style>
<w:style w:type="paragraph" w:styleId="Title">
<w:name w:val="Title"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/>
<w:qFormat/><w:pPr><w:jc w:val="center"/><w:spacing w:after="160"/></w:pPr>
<w:rPr><w:b/><w:sz w:val="40"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="Heading1">
<w:name w:val="heading 1"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/>
<w:qFormat/><w:pPr><w:keepNext/><w:outlineLvl w:val="0"/>
<w:spacing w:before="300" w:after="120"/></w:pPr>
<w:rPr><w:b/><w:color w:val="1F3864"/><w:sz w:val="32"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="Heading2">
<w:name w:val="heading 2"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/>
<w:qFormat/><w:pPr><w:keepNext/><w:outlineLvl w:val="1"/>
<w:spacing w:before="200" w:after="80"/></w:pPr>
<w:rPr><w:b/><w:color w:val="2E5496"/><w:sz w:val="27"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="Heading3">
<w:name w:val="heading 3"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/>
<w:qFormat/><w:pPr><w:keepNext/><w:outlineLvl w:val="2"/>
<w:spacing w:before="160" w:after="60"/></w:pPr>
<w:rPr><w:b/><w:color w:val="404040"/><w:sz w:val="22"/></w:rPr></w:style>
</w:styles>"""

CONTENT_TYPES = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
<Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>
<Override PartName="/word/footer1.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.footer+xml"/>
<Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/>
<Override PartName="/docProps/app.xml" ContentType="application/vnd.openxmlformats-officedocument.extended-properties+xml"/>
</Types>"""

ROOT_RELS = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/>
<Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties" Target="docProps/app.xml"/>
</Relationships>"""

DOC_RELS = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footer" Target="footer1.xml"/>
</Relationships>"""

FOOTER_XML = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:ftr xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:p><w:pPr><w:jc w:val="center"/></w:pPr>
<w:r><w:rPr><w:sz w:val="18"/></w:rPr><w:fldChar w:fldCharType="begin"/></w:r>
<w:r><w:rPr><w:sz w:val="18"/></w:rPr><w:instrText xml:space="preserve"> PAGE </w:instrText></w:r>
<w:r><w:rPr><w:sz w:val="18"/></w:rPr><w:fldChar w:fldCharType="separate"/></w:r>
<w:r><w:rPr><w:sz w:val="18"/></w:rPr><w:t>1</w:t></w:r>
<w:r><w:rPr><w:sz w:val="18"/></w:rPr><w:fldChar w:fldCharType="end"/></w:r>
</w:p></w:ftr>"""




CORE_XML = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:dcterms="http://purl.org/dc/terms/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
<dc:title>{title}</dc:title>
<dc:subject>ArceOS / oscomp-runner kernel internals</dc:subject>
<dc:creator>tools/md_to_docx.py</dc:creator>
<cp:lastModifiedBy>tools/md_to_docx.py</cp:lastModifiedBy>
<dcterms:created xsi:type="dcterms:W3CDTF">{now}</dcterms:created>
<dcterms:modified xsi:type="dcterms:W3CDTF">{now}</dcterms:modified>
</cp:coreProperties>"""

APP_XML = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/extended-properties">
<Application>tools/md_to_docx.py</Application>
<Company>ArceOS</Company>
</Properties>"""


def document_xml(blocks):
    section = ('<w:sectPr><w:footerReference w:type="default" r:id="rId2"/>'
               '<w:pgSz w:w="%d" w:h="%d"/>'
               '<w:pgMar w:top="%d" w:right="%d" w:bottom="%d" w:left="%d" '
               'w:header="851" w:footer="992" w:gutter="0"/>'
               '<w:cols w:space="425"/><w:docGrid w:linePitch="312"/></w:sectPr>'
               % (PAGE_W, PAGE_H, MARGIN_TB, MARGIN_LR, MARGIN_TB, MARGIN_LR))
    return ('<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
            '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" '
            'xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">'
            "<w:body>%s%s</w:body></w:document>" % ("".join(blocks), section))


def save_docx(path, blocks, title, created):
    from datetime import datetime
    now = created or datetime.now().strftime("%Y-%m-%dT%H:%M:%SZ")
    parts = {
        "[Content_Types].xml": CONTENT_TYPES,
        "_rels/.rels": ROOT_RELS,
        "word/document.xml": document_xml(blocks),
        "word/styles.xml": STYLES_XML.format(
            latin=BODY_LATIN, ea=BODY_EA, sz=BODY_HALF_PT),
        "word/_rels/document.xml.rels": DOC_RELS,
        "word/footer1.xml": FOOTER_XML,
        "docProps/core.xml": CORE_XML.format(title=esc(title), now=now),
        "docProps/app.xml": APP_XML,
    }
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as archive:
        for name, data in parts.items():
            archive.writestr(name, data.encode("utf-8"))


# ---------------------------------------------------------------- 主转换 ----

def split_table_row(line):
    """按未转义的 `|` 拆表格行。"""
    body = line.strip()
    if body.startswith("|"):
        body = body[1:]
    if body.endswith("|"):
        body = body[:-1]
    cells, current, escaped = [], [], False
    for ch in body:
        if escaped:
            current.append(ch)
            escaped = False
        elif ch == "\\":
            escaped = True
        elif ch == "|":
            cells.append("".join(current).strip())
            current = []
        else:
            current.append(ch)
    cells.append("".join(current).strip())
    return cells


def is_table_separator(line):
    stripped = line.strip()


def convert(md_text, docx_path, created=None):
    """Markdown → .docx，返回统计信息。"""
    title = "ArceOS / oscomp-runner 内核实现说明"
    for line in md_text.split("\n"):
        if line.startswith("# "):
            title = line[2:].strip()
            break

    body_width = PAGE_W - 2 * MARGIN_LR
    lines = md_text.split("\n")
    blocks, buffer, quote = [], [], []
    stats = {"headings": 0, "code_blocks": 0, "tables": 0, "paragraphs": 0,
             "list_items": 0, "quotes": 0}
    index = 0

    def flush_paragraph():
        nonlocal buffer
        if buffer:
            blocks.append(body_paragraph_xml(" ".join(part.strip() for part in buffer)))
            stats["paragraphs"] += 1
            buffer = []

    def flush_quote():
        nonlocal quote
        if quote:
            blocks.append(quote_xml(" ".join(part.strip() for part in quote)))
            stats["quotes"] += 1
            quote = []

    while index < len(lines):
        line = lines[index]
        stripped = line.strip()

        if not stripped:
            flush_paragraph()
            flush_quote()
            index += 1
            continue

        if stripped.startswith("```"):
            flush_paragraph()
            flush_quote()
            index += 1
            block = []
            while index < len(lines) and not lines[index].strip().startswith("```"):
                block.append(lines[index].rstrip())
                index += 1
            index += 1  # 越过收尾围栏
            blocks.append(code_block_xml(block))
            stats["code_blocks"] += 1
            continue

        heading = re.match(r"^(#{1,6})\s+(.*)$", stripped)
        if heading:
            flush_paragraph()
            flush_quote()
            blocks.append(heading_xml(len(heading.group(1)), heading.group(2).strip()))
            stats["headings"] += 1
            index += 1
            continue

        if stripped.startswith("|"):
            flush_paragraph()
            flush_quote()
            rows = []
            while index < len(lines) and lines[index].strip().startswith("|"):
                row_line = lines[index].strip()
                if not is_table_separator(row_line):
                    rows.append(split_table_row(row_line))
                index += 1
            if rows:
                blocks.append(table_xml(rows, body_width))
                stats["tables"] += 1
            continue

        item = LIST_RE.match(line)
        if item:
            flush_paragraph()
            flush_quote()
            blocks.append(list_item_xml(item.group(1), item.group(2), item.group(3)))
            stats["list_items"] += 1
            index += 1
            continue

        if stripped.startswith(">"):
            flush_paragraph()
            quote.append(stripped[1:].strip())
            index += 1
            continue

        if re.match(r"^(-{3,}|\*{3,}|_{3,})$", stripped):
            flush_paragraph()
            flush_quote()
            index += 1
            continue

        if quote:
            flush_quote()
        buffer.append(line)
        index += 1

    flush_paragraph()
    flush_quote()
    save_docx(docx_path, blocks, title, created)
    return stats


def main(argv):
    if len(argv) < 2:
        sys.stderr.write(__doc__)
        return 2
    source = argv[1]
    target = argv[2] if len(argv) > 2 else re.sub(r"\.md$", "", source) + ".docx"
    with open(source, encoding="utf-8") as handle:
        text = handle.read()
    stats = convert(text, target)
    print("wrote %s (%.1f KiB)" % (target, os.path.getsize(target) / 1024.0))
    print("  headings %(headings)d / tables %(tables)d / code blocks %(code_blocks)d"
          " / paragraphs %(paragraphs)d / list items %(list_items)d" % stats)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))

