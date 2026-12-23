"""Build a separate review copy of the AlvenXOS 167-page report."""

from pathlib import Path
from math import hypot, sin, cos, radians
import hashlib, argparse
from statistics import median
import os, re, json, sys, io, math, collections, textwrap
from reportlab.pdfgen.canvas import Canvas
from reportlab.pdfbase import pdfmetrics as fm
from reportlab.pdfbase.ttfonts import TTFont
from reportlab.lib.colors import HexColor
from reportlab.lib.utils import ImageReader
from functools import lru_cache
from pypdf import PdfReader

from vector_figures import draw_figure

HERE = Path(__file__).resolve().parent
root = HERE.parent
repo = root.parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("output", type=Path, help="a new PDF to create")
parser.add_argument("--display", type=Path, required=True, help="Instrument Sans TTF")
parser.add_argument("--fonts", type=Path, default=Path(os.environ.get("SystemRoot", "")) / "Fonts")
options = parser.parse_args()
if options.output.exists() or options.output.suffix.lower() != ".pdf":
    parser.error("Choose a new .pdf file to avoid changing the published report.")
if not __debug__:
    parser.error("Verification needs assertions enabled.")


def source_sample(sample):
    path = sample["file"]
    file = (repo / path).read_text("utf-8").splitlines()
    rows = [
        (i, file[i - 1].expandtabs(4).rstrip(), i in sample["highlight"]) for i in sample["lines"]
    ]
    excerpt = "\n".join(t for _, t, _ in rows).encode("utf-8")
    if hashlib.sha256(excerpt).hexdigest() != sample["sha256"]:
        raise ValueError("Code excerpt differs from the cited revision: " + path)
    return path, sample["span"], rows, sample["y"]


pages = [{}]
P = [[]]
G = [[]]
CODE = {}
for entry in json.loads((HERE / "pages.json").read_text("utf8")):
    number = entry["number"]
    assert number == len(P)
    pages.append(entry)
    P.append(
        [
            dict(text=txt, origin=(x, y), width=w, size=z, font=f, color=k)
            for txt, x, y, w, z, f, k in entry.get("text", [])
        ]
    )
    G.append(entry.get("graphics", []))
    if "sample" in entry:
        CODE[number] = source_sample(entry["sample"])
assert len(P) == 168 and len(CODE) == 125
TOC = json.loads((HERE / "contents.json").read_text("utf8"))
SHA = "3cd4c60f1c665bcb65ccc341052efd2074377171"
HOME = "https://gitlab.eduxiji.net/T2026103369913254/project3331746-426499/-/"
BASE = HOME + "blob/" + SHA + "/"
DOC = BASE + "docs/contest/"
REF = DOC + "design-report.md"
RUN = DOC + "p0/"
KAI = "https://gitlab.eduxiji.net/educg-group-48535-3229427/T2026181239910993-776/-/blob/fbe3ce550e622265babd347996f92b8abc9dc2fa/Unicus%E5%86%B3%E8%B5%9B%E6%96%87%E6%A1%A3.pdf"
W, H, L, R = 595, 842, 44, 551
c = Canvas(
    str(options.output),
    pagesize=(W, H),
    pageCompression=1,
    invariant=1,
    initialFontName="Helvetica",
)
c.setTitle("AlvenXOS 操作系统设计报告")
c.setSubject("2026 华东区域赛 · OS 原理赛道 · 内核实现方向")
c.setAuthor("AlvenXOS")
c.setCreator("AlvenXOS")
c.setViewerPreference("DisplayDocTitle", "true")
for name, filename in {
    "CN": "msyh.ttc",
    "CB": "msyhbd.ttc",
    "Mono": "consola.ttf",
    "MB": "consolab.ttf",
    "AR": "arial.ttf",
    "AB": "arialbd.ttf",
}.items():
    fm.registerFont(TTFont(name, str(options.fonts / filename)))
N = "101F41"
I = "202F49"
B = "224CCC"
V = "573DB1"
DG = "465A76"
S = "526681"
SO = "CFD9EF"
BG = "F2F5FC"
LB = "E9F0FF"
WH = "FFFFFF"
O = "AC4212"
digits = "0123456789"
pal = {
    "122B43": N,
    "476079": "455875",
    "00786F": B,
    "E4F5F0": "E9EDFF",
    "E6EEF8": "E8EFF9",
    "F5F8FB": "F5F7FC",
    "C4D5DF": SO,
    "FFFFFF": WH,
    "B74A22": O,
    "FCEBDD": "FFF0E1",
    "8CB5C5": "98B0D7",
    "214C5B": "344785",
    "9EBDCD": "9AAED3",
    "8FEAD4": "C6CCFF",
    "B0C8DC": "8296BE",
    "48A49E": "6274CF",
    "346174": "88A1D2",
    "5CE3C7": "6251CF",
    "27485F": "364C8C",
    "356C80": "758BCB",
    "91E8CE": "38298F",
    "FFAD70": "F6A355",
}


def cold(v):
    return pal.get(v, v)


col = lru_cache(None)(lambda h: HexColor("#" + h))


def color(s):
    return "%06X" % s["color"]


def xx(s):
    return s["origin"][0]


def yy(s):
    return s["origin"][1]


def txt(s):
    return s["text"]


def content(i, y1, y2, x1=0, x2=595):
    return [s for s in P[i] if y1 <= yy(s) < y2 and x1 <= xx(s) < x2]


def join(a):
    return "".join(txt(s) for s in a).strip()


def body(i, y1, y2):
    return join(content(i, y1, y2, 42, 49))


def box(x, t, w, h, fill, r=0):
    c.setFillColor(col(fill))
    if r:
        c.roundRect(x, H - t - h, w, h, r, stroke=0, fill=1)
    else:
        c.rect(x, H - t - h, w, h, stroke=0, fill=1)


def rule(x, t, u, v, stroke=SO, sw=0.65):
    c.setLineWidth(sw)
    c.setStrokeColor(col(stroke))
    c.line(x, H - t, u, H - v)


def disc(x, y, r, fill):
    c.setFillColor(col(fill))
    c.circle(x, H - y, r, stroke=0, fill=1)


def polygon(points, bg=None, fg=None, w=0.65, closed=True):
    a = c.beginPath()
    a.moveTo(points[0][0], H - points[0][1])
    for x, y in points[1:]:
        a.lineTo(x, H - y)
    if closed:
        a.close()
    if fg:
        c.setLineWidth(w)
        c.setStrokeColor(col(fg))
    if bg:
        c.setFillColor(col(bg))
    c.drawPath(a, fill=int(bool(bg)), stroke=int(bool(fg)))


def link(x, t, r, b, dest):
    rec = (x, H - b, r, H - t)
    if isinstance(dest, int):
        c.linkRect("", f"p{dest}", rec, relative=0, thickness=0)
    else:
        c.linkURL(dest, rec, relative=0, thickness=0)


@lru_cache(45000)
def unit(t, f="CN"):
    return fm.stringWidth(t, f, 1)


def wid(t, z=11, f="CN"):
    return unit(t, f) * z


def put(x, y, t, z=11, f="CN", ink=I, align="l", limit=None, dest=None):
    t = str(t)
    if not t:
        return 0
    if limit:
        z = min(z, limit / unit(t, f))
    w = wid(t, z, f)
    if align == "c":
        x -= w * 0.5
    if align == "r":
        x -= w
    if x < 13 or x + w > 584:
        print("EDGE", pg, round(x + w), t[:28])
    c.setFillColor(col(ink))
    c.setFont(f, z)
    c.drawString(x, H - y, t)
    if dest:
        link(x, y - z - 3, x + w, y + 4, dest)
    for a in set(t):
        if ord(a) not in fm.getFont(f).face.charWidths and ord(a) > 32:
            miss.add((pg, a, f))
    return w


miss = set()


def arrow(x, y, c1=B):
    rule(x - 5, y + 3, x + 1, y - 3, c1, 1)
    polygon([(x - 4, y - 3), (x + 1, y - 3), (x + 1, y + 2)], None, c1, 1, False)


def outbound(x, y, t, dest, w=480, ink=B, z=9.4, face="CN"):
    tw = put(x, y, t, z, face, ink, limit=w - 13, dest=dest)
    arrow(x + tw + 10, y - 3.4, ink)
    link(x + tw, y - 11, x + tw + 14, y + 3, dest)
    return tw + 12


def fmt(t):
    t = re.sub(r"(?<=\S)；", "。", t)
    t = t.replace("绿色表示", "蓝色表示").replace("绿色为接收量", "靛蓝色为接收量")
    t = t.replace(
        "原记录第 8.4 节列出了两次补收。", "本报告第 7.7 节（第 126 页）列出了首批两次补收。"
    )
    return t


def wrap(t, w, z, f="CN"):
    toks = re.findall(r"[A-Za-z0-9_]+(?:[.\\/+%-][a-zA-Z0-9_]+)*|.", t)
    lines = []
    buf = ""
    for tok in toks:
        if wid(buf + tok, z, f) > w and buf:
            if tok in "、，。：！？）】》」％”’.,;:%)]" or buf[-1] in "（【《“「":
                shift = 1
                if re.search("[a-zA-Z0-9_]", buf[-1]):
                    shift = len(re.search(r"[A-Za-z0-9_.]+$", buf)[0])
                lines.append(buf[:-shift].rstrip())
                buf = buf[-shift:]
            else:
                lines.append(buf.rstrip())
                buf = ""
        buf = (buf + tok).lstrip()
    if buf:
        lines.append(buf.rstrip())
    return lines


def para(t, x, y, width, height, z=11.7, step=20.2, ink=I, f="CN", balance=True):
    t = fmt(t)
    z0 = z
    for ctr in range(80):
        lh = min(step, z * 1.79)
        lines = wrap(t, width, z, f)
        if not lines:
            return 0
        tiny = len(lines) > 1 and wid(lines[-1], z, f) < min(width * 0.15, 56)
        if (len(lines) - 1) * lh + z * 0.4 <= height and (not tiny or z < z0 - 0.55):
            break
        z -= 0.085
    if z < 8.9:
        print("PARA SMALL", pg, round(z, 1), len(lines), t[:24])
    if balance and len(lines) > 1 and wid(lines[-1], z, f) < width * 0.21:
        target = max(width * 0.88, wid(t, z, f) / len(lines))
        for bias in [9, 16, 26, 35, 45, 55]:
            alt = wrap(t, min(width, target + bias), z, f)
            if len(alt) == len(lines):
                lines = alt
                break
    for j, line in enumerate(lines):
        put(x, y + lh * j, line, z, f, ink, limit=width)
    return y + lh * (len(lines) - 1)


def chapter(n):
    return next(a for a in reversed(TOC) if a[0] == 1 and a[2] <= n)


def parts(n):
    return pages[n]["section"], pages[n]["heading"]


topics = collections.defaultdict(list)
for n in range(8, 168):
    topics[parts(n)[0]].append(n)
IDX = {t.split()[0]: n for lv, t, n in TOC if n >= 8}
TOCP = {
    t.split()[0]: 3 + (i >= 32) + (i >= 61) + (i >= 100) + (i >= 139)
    for i, (lv, t, n) in enumerate(TOC[2:])
}


def foot(n):
    rule(L, 792, R, 792)
    put(L, 812, "AlvenXOS", 9, "AB", N, dest=1)
    put(100, 812, "3cd4c60", 8.6, "Mono", DG, dest=HOME + "commit/" + SHA)
    if n > 7:
        ch = int(chapter(n)[1].split()[0])
        for j in range(13):
            peak = 4 if j == ch else 1.3
            x = 198 + j * 15.4
            box(x, 809 - peak * 0.5, 12.4, peak, B if j == ch else "AABBDC" if j < ch else "DDE4F5")
            link(x - 1, 801, x + 13.4, 817, IDX[str(j)])
    else:
        put(297.5, 812, "RV64    /    LOONGARCH64", 8.3, "AB", DG, "c")
    if n != 3:
        put(442, 812, "目录", 9, "CB", B, dest=3)
    put(508, 813, f"{n:03d}", 11, "MB", N, "r", dest=max(1, n - 1))
    put(R, 813, "/ 167", 9.7, "Mono", S, "r", dest=min(167, n + 1))


def head(n):
    no, title = parts(n)
    _, h, start = chapter(n)
    num, chaptername = h.split(None, 1)
    a = put(L, 35, "CH. " + num.zfill(2), 9, "MB", B, dest=TOCP[no])
    box(L + a + 11, 27, 1, 9, SO)
    put(L + a + 23, 35, chaptername, 9.45, "CB", N, dest=start)
    right = pages[n]["chapter"]
    if "源码版本" in right:
        right = "RISC-V 64    /    LoongArch64"
    put(R, 35, right, 9.1, "CN", DG, "r", dest=TOCP[no])
    rule(L, 49, R, 49)
    box(L, 48, 37, 2, B)
    bucket = topics[no]
    multi = len(bucket) > 1
    put(L, 91, no, 17.5, "MB", B, limit=60, dest=bucket[0] if n != bucket[0] else TOCP[no])
    if multi and no == "6.5":
        title = title.split("·")[0].strip()
    put(110, 91, title, 21.2, "CB", N, limit=378 if multi else 441)
    if multi:
        cur = bucket.index(n) + 1
        put(R, 90, f"{cur} / {len(bucket)}", 10.5, "MB", V, "r", dest=bucket[cur % len(bucket)])
    foot(n)


def canon(n):
    a = content(n, 761, 790)
    s = join(a)
    if n in {10, 24, 30, 59, 71, 94, 125, 127, 136, 147, 148, 149, 151, 153, 155, 156, 162, 163}:
        line = {
            10: 32,
            24: 172,
            30: 476,
            59: 261,
            71: 322,
            94: 196,
            125: 391,
            127: 411,
            136: 272,
            147: 529,
            148: 610,
            149: 624,
            151: 610,
            153: 519,
            155: 565,
            156: 561,
            162: 337,
            163: 632,
        }[n]
        return s, REF + "#L" + str(line)
    if n in (116, 126):
        return s, RUN + "README.md#L14"
    if n == 55:
        return s, DOC + "evidence/vm-wait.txt#L11"
    if n == 150:
        return s, BASE + "docs/kernel-internals.md#L1102"
    if n in (8, 33, 34, 44, 49, 57, 58, 60, 95, 102, 107, 122):
        spot = {
            8: "main.rs#L219",
            33: "process.rs#L2493",
            34: "process.rs#L2493",
            44: "process.rs#L2711",
            49: "/arceos/modules/axmm/src/aspace.rs#L722",
            57: "/arceos/modules/axmm/src/backend/compressed.rs#L94",
            58: "/arceos/modules/axmm/src/aspace.rs#L1114",
            60: "/arceos/modules/axmm/src/aspace.rs#L120",
            95: "process.rs#L436",
            102: "syscall.rs#L375",
            107: "uaccess.rs#L110",
            122: "epoll.rs#L204",
        }[n]
        return s, BASE + (spot[1:] if spot.startswith("/") else "compat/oscomp-runner/src/" + spot)
    if n == 11:
        return "原始材料    docs/contest/design-report.md    /    3cd4c60", REF
    if n == 165:
        return "参考文献    Unicus · Kairix 决赛文档    /    第 9、70 页", KAI
    for token, ref in [
        ("verify.py", RUN + "verify.py"),
        ("vm-wait.txt", DOC + "evidence/vm-wait.txt"),
        ("p0/", RUN + "README.md"),
        ("kernel-internals.md", BASE + "docs/kernel-internals.md"),
        ("integration/", DOC + "evidence/integration/README.md"),
    ]:
        if token in s:
            return s, ref
    if "design-report.md" in s or "资料摘编" in s:
        m = re.search(r"\bL(\d+)", s)
        return s, REF + ("#L" + m[1] if m else "")
    if n in CODE:
        return s, BASE + CODE[n][0] + "#L" + CODE[n][1].split("–")[0]
    if 110 <= n <= 114:
        return s, BASE + "compat/oscomp-runner/src/syscall.rs#L375"
    return s, HOME + "commit/" + SHA


def refbar(n):
    a, u = canon(n)
    if n in CODE and CODE[n][3] == 389:
        no = parts(n)[0]
        ix = topics[no]
        path = CODE[n][0]
        root = path.rsplit("/", 1)[0] if "/" in path else ""
        src = "源码目录    /    " + (root or "AlvenXOS")
        outbound(L, 772, src, HOME + "tree/" + SHA + ("/" + root if root else ""), 402, S, 8.65)
        t = "查看本章目录"
        put(R, 772, t, 8.8, "CB", B, "r", dest=TOCP[parts(n)[0]])
    elif a:
        outbound(L, 772, a, u, 505, DG, 8.7)


def h3(t, y):
    box(L, y - 11, 2.8, 12.5, B)
    put(L + 11, y, t, 13.9, "CB", N, limit=490)


def spantext(v, dx=0, dy=0):
    s = txt(v)
    face = (
        ("MB" if "Bold" in v["font"] else "Mono")
        if "Consolas" in v["font"]
        else ("CB" if "Bold" in v["font"] else "CN")
    )
    z = v["size"]
    ink = cold(color(v))
    s = s.replace("橙色分支保留原物理帧", "跳过或回退时保留原物理帧")
    if "绿色" in s:
        s = s.replace("灰蓝为发送量，绿色为接收量", "上行为发送量，下行为接收量").replace(
            "绿色表示", "蓝色表示"
        )
    if "原记录第 8.4 节" in s:
        s = s.replace("原记录第 8.4 节列出了两次补收。", "两次补收详见本报告第 126 页。")
    put(xx(v) + dx, yy(v) + dy, s, z, face, ink, limit=max(1, v["width"] + 0.15))


def vector(n, y1, y2, dx=0, dy=0, labels=True):
    for g in G[n]:
        x, t, r, b = g["rec"]
        if not y1 <= (t + b) * 0.5 < y2:
            continue
        fill, stroke = cold(g["fill"]), cold(g["stroke"])
        if fill:
            c.setFillColor(col(fill))
        if stroke:
            c.setStrokeColor(col(stroke))
            c.setLineWidth(max(0.6, g["width"] or 0.55))
        path = c.beginPath()
        for k, *pts in g["path"]:
            if k == "re":
                x0, y0, x1, yh = pts[0]
                path.rect(x0 + dx, H - yh - dy, x1 - x0, yh - y0)
            elif k in ("l", "c"):
                if k == "l" or pts == g["path"][0][1:]:
                    path.moveTo(pts[0][0] + dx, H - pts[0][1] - dy)
                if k == "l":
                    path.lineTo(pts[1][0] + dx, H - pts[1][1] - dy)
                else:
                    path.curveTo(*[a for pt in pts[1:] for a in [pt[0] + dx, H - pt[1] - dy]])
        if g["close"]:
            path.close()
        c.drawPath(path, fill=int(fill is not None), stroke=int(stroke is not None))
    if labels:
        for v in content(n, y1, y2):
            spantext(v, dx, dy)


def cover():
    box(0, 0, W, H, "F6F8FF")
    box(L, 41, 34, 2.3, B)
    put(L, 68, "2026 华东区域赛    /    OS 原理赛道    /    内核实现方向", 10.8, "CB", N)
    put(R, 67, "KERNEL DESIGN", 10.8, "MB", B, "r")
    # This area is reserved for the actual team mark if supplied.
    logo = root / "assets" / "AlvenXOS-icon.png"
    from PIL import Image

    with Image.open(logo) as im:
        im.thumbnail((800, 800))
        c.drawImage(
            ImageReader(im),
            R - 68,
            H - 170,
            width=63,
            height=63,
            preserveAspectRatio=True,
            anchor="c",
            mask="auto",
        )

    put(L - 2, 166, "AlvenXOS", 66, "AB", N)
    put(L, 217, "操作系统设计报告", 32, "CB", N)
    put(L, 253, "双架构内核实现与实验分析", 15, "CN", DG)
    put(R, 253, "RISC-V 64   /   LoongArch64", 11.7, "AB", B, "r")

    # Axonometric bus, contact pads and two processor tiles.
    def iso(u, v, z=0):
        return (298 + 1.11 * (u - v), 492 + 0.437 * (u + v) - z)

    def path(pts, stroke, w=0.6):
        polygon(pts, None, stroke, w, False)

    def tile(x, y, z, a, b):
        return [iso(u, v, z) for u, v in ((x, y), (x + a, y), (x + a, y + b), (x, y + b))]

    def cube(x, y, z, a, b, h, cap, face, side, edge=None):
        q = tile(x, y, z, a, b)
        u = tile(x, y, z - h, a, b)
        for j, k in [(1, side), (2, face)]:
            polygon([q[j], q[j + 1], u[j + 1], u[j]], k, edge, 0.48)
        polygon(q, cap, edge, 0.55)

    c.saveState()
    clip = c.beginPath()
    clip.rect(0, H - 716, W, 429)
    c.clipPath(clip, stroke=0, fill=0)
    for r in range(-15, 16):
        for side in (0, 1):
            a, b = (1, 0) if side else (0, 1)
            x, y = iso(a * 16 * r - 290 * b, b * 16 * r - 290 * a, -32)
            u, v = iso(a * 16 * r + 290 * b, b * 16 * r + 290 * a, -32)
            rule(x, y, u, v, "DFE6F9", 0.48)
    for i in range(-9, 10):
        for j in range(-9, 10):
            if (i + j) % 3 == 0:
                disc(*iso(i * 32, j * 32, -32), 0.95, "BECCEE")
    for a in (-1, 1):
        for b in (1, -1):

            def p(u, v):
                return iso(a * (u if b == 1 else v), a * (v if b == 1 else u), 0)

            for j in range(-7, 8):
                y = j * 12
                dx = 145 + (7 - abs(j)) * 5
                dir1 = 1 if j >= 0 else -1
                end = y + dir1 * 20
                far = 236 + ((j + 7) * 23 % 72)
                k = ["9BB1EC", "A9BDF1", "4966CD", "8B9FE5", "B4C6ED"][(j + 7) % 5]
                path([p(94, y), p(dx, y), p(dx + 20, end), p(far, end)], k, 0.85 if j % 3 else 1.6)
                disc(*p(far, end), 2.3, k)
    for z, scale, caps, left, right in [
        (-13, 115, "2D53CF", "193789", "142F73"),
        (16, 107, "EDF2FF", "A1B7F5", "8CA4EC"),
        (43, 104, "172D64", "0B2050", "111E43"),
    ]:
        cube(-scale, -scale, z, 2 * scale, 2 * scale, 10, caps, left, right, "496CD6")
        w = scale - 7
        polygon(tile(-w, -w, z, 2 * w, 2 * w), None, "7493F1", 0.55)
        for r in range(22):
            v = -scale + 6 + r * (scale * 2 - 12) / 21
            for j in [0, 1]:
                q = iso(v, scale, z) if j else iso(scale, v, z)
                rule(*q, q[0], q[1] + 5, "EAC59D" if r % 5 == 2 else "A2BBFF", 1.6)
    for j in range(22):
        v = -86 + j * 8
        for side in [0, 1, 2, 3]:

            def rot(x, y):
                return (
                    iso(x, y, 43)
                    if side == 0
                    else (
                        iso(y, x, 43)
                        if side == 1
                        else iso(-x, -y, 43) if side == 2 else iso(-y, -x, 43)
                    )
                )

            path([rot(v, 92), rot(v, 83), rot(v * 0.73, 68)], "779AE9", 0.7)
            disc(*rot(v, 92), 1.45, "C9D9FF")
    cube(-68, -68, 56, 136, 136, 11, "5080FC", "3051C6", "1B45B2", "C2CCFF")
    for x, y, a, b, cc in [
        (-64, -64, 75, 69, "E0EBFF"),
        (15, -64, 49, 69, "AFC7FF"),
        (-64, 9, 75, 55, "4E69EF"),
        (15, 9, 49, 55, "8A89FE"),
    ]:
        cube(x, y, 60, a, b, 4, cc, "203998", "283F97", "F6F7FF")
        for i in range(4, int(a) - 3, 7):
            for j in range(4, int(b) - 3, 7):
                if (i + j) % 5 == 0:
                    continue
                polygon(tile(x + i, y + j, 60, 4, 4), "5277EC" if y < 0 else "C0CDFF")
    for q in [(-61, -61, 19, 14), (18, 13, 17, 12)]:
        polygon(tile(q[0], q[1], 60, q[2], q[3]), "F7AA58")
    c.restoreState()
    rule(L, 734, R, 734, "B3C4EB")
    put(L, 762, "ArceOS     /     Linux ABI     /     Rust", 12, "AB", N)
    put(R, 762, "源码   3cd4c60", 10.6, "CB", N, "r", dest=HOME + "commit/" + SHA)
    for x, t, tar in [
        (L, "摘要", 2),
        (121, "目录", 3),
        (194, "总体架构", 8),
        (290, "实验结果", 152),
        (389, "复现方法", 147),
    ]:
        outbound(x, 803, t, tar, 93, B, 10.3, "CB")
    put(R, 803, "167 页", 9.6, "CN", DG, "r")


def table(x, y, width, rows, fracs, rh, z=10.3, head=27, left=(), links={}):
    for k, row in enumerate(rows):
        dy = head if not k else rh if isinstance(rh, (float, int)) else rh[k - 1]
        box(x, y, width, dy, N if k == 0 else ("F0F4FD" if k % 2 else "FAFBFF"))
        u = x
        for j, (s, frac) in enumerate(zip(row, fracs)):
            w = frac * width
            ink = WH if k == 0 else B if j == 0 else I
            face = "CB" if k == 0 or j == 0 else "CN"
            data = s.split("\n")
            for h, t in enumerate(data):
                put(
                    u + 9 if j in left else u + w / 2,
                    y + dy / 2 + z * 0.36 + (h - (len(data) - 1) / 2) * 14,
                    t,
                    z if k else min(z, 10.1),
                    face,
                    ink,
                    "l" if j in left else "c",
                    w - 14,
                )
            if (k, j) in links:
                link(u, y, u + w, y + dy, links[(k, j)])
            u += w
        y += dy
    rule(x, y, x + width, y)
    return y


def abstract():
    put(L, 35, "AlvenXOS", 11, "AB", B, dest=1)
    put(R, 35, "ABSTRACT", 9.4, "MB", S, "r")
    rule(L, 49, R, 49)
    box(L, 48, 37, 2, B)
    put(L, 100, "摘要", 27, "CB", N)
    put(
        R,
        99,
        "源码解读   3cd4c60     /     实测源码   8c7db19",
        9.6,
        "CN",
        S,
        "r",
        dest=RUN + "README.md",
    )
    para(body(2, 130, 230), L, 141, 507, 67, 12, 21.2)
    front_findings()
    h3("双架构统一验收", 342)
    outbound(430, 342, "首批运行清单", RUN + "runs.tsv", 115, B, 9.6)
    rows = [["平台与目录", "基础程序", "定向 LTP", "网络测点", "清场后残留"]]
    for name in ["RV64   glibc", "RV64   musl", "龙芯   glibc", "龙芯   musl"]:
        rows.append([name, "32 / 32", "5 / 5", "5 / 5", "0"])
    table(
        L,
        363,
        507,
        rows,
        [0.25, 0.19, 0.19, 0.19, 0.18],
        32,
        11,
        29,
        [0],
        {
            (j, 0): RUN + path
            for j, path in enumerate(["rv.txt#L161", "rv.txt#L706", "la.txt#L95", "la.txt#L648"], 1)
        },
    )
    para(
        "首批验收使用单核 QEMU，每种架构启动一次。四组共记录 144 条 LTP 成功断言和 152 次会话清理。RV64 musl 和龙芯 glibc 各有一个网络后台任务由运行器终止。两次启动结束时均只剩 init。",
        L,
        551,
        507,
        60,
        11.4,
        19.2,
    )
    para(
        "归档还包含同一宿主上的脚本复跑。重新导出源码并构建后，四组再次通过，内核摘要改变，测试盘摘要一致。本次整理复核已有记录。整盘十二套、多核压力及实板表现需另行验证。",
        L,
        623,
        507,
        60,
        11.4,
        19.2,
    )
    rule(L, 699, R, 699)
    put(L, 725, "关键词", 10.3, "CB", B)
    put(L + 55, 725, body(2, 720, 739).split("关键词")[-1].strip(), 10.5, "CN", I, limit=442)
    outbound(L, 766, "总体架构", 8)
    outbound(170, 766, "阅读路线", 11)
    outbound(300, 766, "复现方法", 147)
    outbound(430, 766, "双架构结果", 152)
    foot(2)


def contents(n):
    r = n - 3
    put(L, 52, "目录", 23, "CB", N)
    put(108, 51, "CONTENTS", 10, "MB", B)
    for k in range(5):
        x = 399 + 31 * k
        if k == r:
            box(x, 32, 26, 26, B, 4)
        put(x + 13, 49, f"{k+1:02d}", 10.4, "MB", WH if r == k else DG, "c", dest=k + 3)
        link(x, 32, x + 26, 58, k + 3)
    rule(L, 71, R, 71)
    rows = TOC[2:][[0, 32, 61, 100, 139][r] : [32, 61, 100, 139, 160][r]]
    h = min(23.7, 688 / len(rows))
    for j, (level, title, tar) in enumerate(rows):
        no, t = title.split(None, 1)
        top = 78 + j * h
        if level == 1:
            box(L, top, 507, h - 0.7, LB)
            box(L, top, 2.4, h - 0.7, B)
        elif level == 2:
            rule(L + 20, top, R, top, "E1E8F7", 0.5)
        z = [0, 11.4, 10.5, 9.9][level]
        x = L + 10 + (level - 1) * 14
        y = top + h * 0.5 + 0.36 * z
        put(x, y, no, z, "MB" if level < 3 else "Mono", B if level != 3 else S)
        wt = put(
            x + 50,
            y,
            t,
            z,
            "CB" if level < 3 else "CN",
            B if level == 1 else N if level == 2 else DG,
            limit=369,
        )
        put(
            R - 9,
            y,
            f"{tar:03d}",
            z,
            "MB" if level < 3 else "Mono",
            B if level == 1 else N if level == 2 else S,
            "r",
        )
        link(L, top, R, top + h - 0.65, tar)
    if n == 7:
        y = 78 + len(rows) * h + 30
        rule(L, y, R, y)
        put(L, y + 30, "实验与复现", 13.2, "CB", N)
        for i, (a, p) in enumerate(
            [
                ("定时器七档对照", 31),
                ("固定页读回", 55),
                ("EXT4 范围读", 71),
                ("网络实测", 126),
                ("复建与命令", 147),
                ("分组验收", 152),
            ]
        ):
            x = L + (i % 2) * 265
            k = y + 62 + int(i / 2) * 32
            put(x, k, f"{p:03d}", 10.5, "MB", B)
            outbound(x + 35, k, a, p, 195, N, 10.6)
    foot(n)


# Code samples are retrieved by their original repository line numbers.
def synline(x, y, t, z, hot=False):
    pat = r'//.*|# .*|"(?:[^"\\]|\\.)*"|[A-Za-z_]\w*|\d+\w*|.'
    kw = {
        "pub",
        "self",
        "fn",
        "return",
        "if",
        "else",
        "as",
        "unsafe",
        "mut",
        "const",
        "in",
        "match",
        "use",
        "for",
        "let",
        "impl",
        "while",
        "match",
        "def",
        "bool",
        "u8",
        "u32",
        "u64",
        "usize",
        "isize",
        "static",
        "async",
        "break",
        "continue",
        "loop",
        "struct",
        "impl",
        "enum",
        "extern",
        "true",
        "false",
        "Some",
        "None",
        "Err",
        "Ok",
        "where",
        "ref",
        "trait",
        "from",
    }
    for m in re.finditer(pat, t):
        a = m[0]
        if a.startswith(("//", "# ")):
            k = "BBC9E6"
        elif a.startswith('"'):
            k = "FFD095"
        elif a in kw:
            k = "D1BBFF"
        elif a[0].isdigit():
            k = "FFD29F"
        elif a[0].isupper() or t[m.end() :].startswith("("):
            k = "9FCAFF"
        else:
            k = "HOTCODE" if hot else "E5EAFF"
        if a.isspace():
            x += wid(a, z, "Mono")
            continue
        font = "Mono" if a.isascii() else "CN"
        x += put(x, y, a, z, font, k)


def codesplit(st, maxw, z):
    def take(t):
        return sum(
            wid(v, z, "Mono" if v.isascii() else "CN")
            for v in re.findall("[\\x00-\\x7f]+|[^\\x00-\\x7f]+", t)
        )

    if take(st) <= maxw:
        return [st]
    indent = min(len(st) - len(st.lstrip()) + 3, 14)
    pre = " " * indent
    lines = []
    while take(st) > maxw:
        cut = max(1, max([j for j in range(1, len(st) + 1) if take(st[:j]) < maxw] + [0]))
        ok = [
            j
            for j in range(1, len(st) - 4)
            if j <= cut
            and j > cut * 0.51
            and (st[j - 1] in " ,(:，" or st[j] == ".")
            and st[j:].strip(" );}, ")
        ]
        k = min(ok, key=lambda j: abs(j - cut * 0.79)) if ok else cut
        lines.append(st[:k].rstrip())
        st = pre + st[k:].lstrip()
    lines.append(st)
    return lines


def sample(n, caption=None, end=None):
    path, refs, pairs, top = CODE[n]
    special = top > 400
    dest = BASE + path + "#L" + refs.replace("–", "-")
    if caption is None:
        caption = 482 if special else 383
    a = put(L, caption, "源码", 10.3, "CB", B)
    put(L + a + 11, caption, "/", 10, "CN", S)
    outbound(
        L + a + 28, caption, path + "    L" + refs.replace("–", "-"), dest, 451, DG, 9.6, "Mono"
    )
    y = caption + 13
    if end is None:
        end = 624 if special else 598
    ht = end - y
    box(L, y, 507, ht, "111F40", 4)
    rule(82, y + 10, 82, end - 10, "35466E", 0.5)
    margin = min(len(s) - len(s.lstrip()) for k, s, v in pairs if s.strip())
    for j in range(38):
        z = 10.15 - 0.068 * j
        cr = []
        for k, t, h in pairs:
            for line, t2 in enumerate(codesplit(t[margin:], 446, z)):
                cr.append((k if not line else "", t2, h))
        if (len(cr) - 1) * z * 1.31 + z + 17 <= ht:
            break
    if z < 8.3:
        print("small code", n, z)
    dy = min(z * 1.59, (ht - 19 - z) / max(1, len(cr) - 1))
    y0 = y + ht / 2 + 0.34 * z - dy * (len(cr) - 1) / 2
    for a, (ix, src, hot) in enumerate(cr):
        yy0 = y0 + dy * a
        if hot:
            box(83, yy0 - 0.84 * dy, 467, dy, "223966")
            box(L, yy0 - 0.84 * dy, 2, dy, "95ABFF")
        if ix != "":
            target = BASE + path + "#L" + str(ix)
            put(
                74,
                yy0,
                str(ix),
                max(8.1, min(z * 0.90, 8.9)),
                "Mono",
                "B2BED9",
                "r",
                dest=None if n in FIGURES else target,
            )
            if n in FIGURES:
                # Bound each link by its own row, even on tightly spaced code.
                link(L + 2, yy0 - 0.80 * dy, 80, yy0 + 0.18 * dy, target)
        synline(93, yy0, src, z, hot)


def diagram(n):
    data = content(n, 207, 375)
    put(L, 197, "图解", 10.3, "CB", B)
    put(L + 30, 197, parts(n)[0], 10, "MB", DG)
    kind = pages[n].get("layout")
    no, title = parts(n)
    if kind == "rows" and len(data) == 9:
        labels = "按行阅读"
        for k in range(3):
            y = 211 + k * 47
            for j in range(3):
                x = L + 176 * j
                item = data[k * 3 + j]["text"]
                box(x, y, 155, 39, [BG, "E9EFFF", "E7E9FF"][j], 3)
                put(
                    x + 77.5,
                    y + 23.6,
                    item,
                    10.5,
                    "CB" if j in [0, 2] else "CN",
                    [N, I, "353D9F"][j],
                    "c",
                    139,
                )
                if j < 2:
                    rule(x + 158, y + 19.5, x + 172, y + 19.5, "8295C0", 0.9)
                    polygon(
                        [(x + 172, y + 19.5), (x + 167.7, y + 17), (x + 167.7, y + 22)], "6C81B5"
                    )
    elif kind == "steps" and len(data) == 12 and txt(data[0]) == "1":
        labels = "按步骤阅读"
        for j in range(3):
            x = L + j * 175
            y = 211
            box(x, y, 157, 132, "F0F4FE" if j != 2 else "E9EBFF", 3)
            put(x + 13, y + 23, "0" + str(j + 1), 11, "MB", B)
            rule(x + 38, y + 19, x + 143, y + 19, "B4C4EB")
            for ix, yr in enumerate([51, 76, 111], 1):
                put(
                    x + 13,
                    y + yr,
                    txt(data[4 * j + ix]),
                    10.8 if ix != 2 else 10,
                    ["CN", "CB", "CN", "CB"][ix],
                    [N, N, DG, B][ix],
                    limit=134,
                )
    else:
        vector(n, 206, 370, dy=-3)
        labels = "关系与时序"
    related_diagram(no, 197)


def related_diagram(no, baseline):
    related = {
        0: (8, "总体架构"),
        1: (11, "阅读方法"),
        2: (34, "进程回收时序"),
        3: (60, "匿名页生命周期"),
        4: (71, "EXT4 范围读取"),
        5: (94, "信号退出对照"),
        6: (110, "系统调用索引"),
        7: (126, "回环测量"),
        8: (136, "设备验收"),
        9: (147, "构建清单"),
        11: (155, "版本沿革"),
    }
    target, lab = related.get(int(no.split(".")[0]), (11, "阅读方法"))
    put(R, baseline, lab + "    /    " + str(target).zfill(3), 9.35, "CN", DG, "r", dest=target)


# Match report pages to the SVG numbers shared with the slides and README.
FIGURES = {
    8: 1, 105: 2, 25: 3, 30: 4, 46: 5, 68: 6, 72: 7, 96: 8,
    117: 9, 129: 10, 52: 11, 152: 12,
}


def place_figure(n, top=154):
    source = root / "figures" / f"{FIGURES[n]:02}.svg"
    draw_figure(c, source, L, top, R - L, H)


def illustrated_code(n):
    place_figure(n)
    caption = 477
    original_cap = 627
    if n == 30:
        # The diagram highlights 1 ms. Preserve the other three rows of the
        # former excerpt as well. Page 31 carries the full seven-bin table.
        put(L, 478, "B / C 中位数（ms）", 9.4, "CB", DG)
        for x, value in (
            (140, "5 ms × 300     9.994 / 5.234"),
            (274, "10 ms × 100     20.020 / 10.229"),
            (417, "100 ms × 10     100.356 / 100.241"),
        ):
            put(x, 478, value, 9.3, "CN", I, limit=134)
        caption = 503
        original_cap = 651
    elif n == 152:
        put(L, 478, "首批清场信号按排队的 SIGKILL 数量统计。网络项记录测点，退出和清场以脚本为单位。", 10.1, "CN", DG, limit=506)
        caption = 503
        original_cap = 651
    else:
        related_diagram(parts(n)[0], caption)
    sample(n, caption=caption, end=634)
    h3(body(n, original_cap - 1, original_cap + 1), 659)
    text = body(n, original_cap + 4, 755)
    # Retain details unique to the smaller diagrams which these SVGs replace.
    lead = {
        46: "alloc 持有物理帧，linear 直接映射，二者的释放责任不同。共享页与全局零页还需区分写入语义。",
        52: "若从距页尾 16 字节处传输 48 字节，内核先固定本页并提交 16 字节，再固定下一页并提交 32 字节。",
        72: "定位区段时还需识别空洞，预读窗口不能越过设备末尾。",
        96: "已标记删除的共享段 S 在 A 分离后仍供 B 使用，直至 B 解除最后一次挂接。",
        105: "可重启等待保存原 PC 和参数，按信号处置决定是否重启。普通错误以 −4095 至 −1 表示。",
        117: "外部帧从设备进入，本机回环帧走内存队列。接收端用 prefer_loopback 交替考虑两种来源。",
        129: "平台配置提供基址和长度，匹配的驱动将设备注册到设备集合，再交上层初始化。",
    }
    end = para(lead.get(n, "") + text, L, 684, 507, 60 if n != 68 else 43, 11.35, 18.3)
    assert end < (732 if n == 68 else 751), (n, end)


def overview():
    place_figure(8, 174)
    h3("从资源入口追踪内核对象", 521)
    for index, (entry, objects, modules) in enumerate((
        ("PCB 与线程组", "任务、寄存器现场与定时器", "axtask"),
        ("地址空间", "页表与物理帧", "axmm"),
        ("描述符表", "文件、管道与套接字", "axfs 与 axnet"),
    )):
        y = 553 + 30 * index
        put(L, y, entry, 11.4, "CB", B)
        put(191, y, objects, 11.4, "CN", I)
        put(R, y, modules, 11.4, "CN", DG, "r")
        rule(L, y + 10, R, y + 10, "DCE3F3", 0.7)
    para(body(8, 660, 730), L, 660, 507, 78, 11.7)


def programming(n):
    if n in FIGURES:
        return illustrated_code(n)
    top = CODE[n][-1]
    if top == 389:
        diagram(n)
    else:
        vector(n, 180, 470)
    sample(n)
    cap = 627 if top == 389 else 651
    h3(body(n, cap - 1, cap + 1), cap + 5 if cap == 627 else cap + 2)
    t = body(n, cap + 4, 755)
    if n in code_notes:
        return code_end(n, cap)
    if n == 55:
        t = t.replace("下方三格", "图下方三格")
    para(t, L, cap + 33, 507, 752 - cap - 33, 11.7, 20.4)


def matrix(n):
    if n == 31:
        return timer_page()
    if n == 166:
        put(L, 202, "表 12-2    复用组件与功能边界", 10.7, "CB", B)
        rows = [
            ["组件", "版本", "内核中的用途", "组件许可"],
            [
                "ArceOS / axplat",
                "0.2.0 / 平台包",
                "任务、页表、时钟与平台抽象",
                "GPL-3.0-or-later 或\nApache-2.0 或 MulanPSL-2.0",
            ],
            ["ext4-view", "0.9.3", "只读根盘元数据与范围读取", "MIT 或 Apache-2.0"],
            ["rsext4", "0.9.2", "ext2 卷接入", "Apache-2.0"],
            ["fatfs", "0.4.0", "VFAT 文件系统", "MIT"],
            ["virtio-drivers", "0.13.0", "VirtIO 设备传输", "MIT"],
            ["smoltcp", "0.12.0", "链路、网络与传输协议", "0BSD"],
            ["musl", "1.2.5", "解释器及用户态运行环境", "主体 MIT，详见 COPYRIGHT"],
        ]
        table(L, 218, 507, rows, [0.195, 0.157, 0.315, 0.333], [49] + [34] * 6, 9.8, 27, [0, 2, 3])
        link(L, 218, R, 498, REF + "#L596-606")
    else:
        vector(n, 181, 514)
    if n in matrix_tails:
        return matrix_tails[n]()
    h3(body(n, 528, 531).replace("本次反馈如何落实", "从参考结构到本队实现"), 541)
    para(body(n, 548, 650), L, 572, 507, 68, 11.7, 20)
    t = join(content(n, 652, 758))
    if n == 11:
        t = "目录列出每节首页，书签可直达续页。点击上表节号、页脚章节刻度或代码路径即可跳转。资料摘编中的 L 行号指向 3cd4c60 下的 docs/contest/design-report.md，源码栏行号对应所示文件。"
    if n == 167:
        t = "仓内附录引述的华东区域赛技术方案要求作品文档采用 CC BY-SA 4.0。团队还需核对文档授权范围、上游通知、第三方代码、运行库和镜像来源，并保留复核记录。组件许可仅适用于相应组件。"
    if t:
        box(L, 653, 507, 83, "F0F3FF", 2)
        box(L, 653, 2.5, 83, V)
        para(t, L + 14, 678, 478, 53, 11.1, 18.5)
    if n == 11:
        for j, paths in enumerate(
            [(18, 33, 86), (44, 61, 80), (12, 71, 106), (116, 122, 142), (151, 152, 167)]
        ):
            y = 280 + j * 47.8
            for k, tar in enumerate(paths):
                bounds = [167, 224, 255, 311]
                link(bounds[k], y - 18, bounds[k + 1], y + 18, tar)
        link(L, 653, R, 736, REF)
    if n == 165:
        link(L, 225, R, 509, KAI)
    if n == 167:
        link(L, 653, R, 736, DOC + "appendix.md#L39")
    if n == 126:
        link(L, 224, R, 513, RUN + "README.md#L14")
    if n == 31:
        link(L, 224, R, 513, DOC + "evidence/la-rearm.txt")


def proof(n):
    h = next(s for s in content(n, 300, 750, 42, 47) if s["size"] > 12)
    pos = yy(h)
    vector(n, 170, pos - 5)
    for q in content(n, 187, pos, 42, 48):
        m = re.fullmatch(r"L(\d+)", txt(q))
        if m:
            link(42, yy(q) - 11, 81, yy(q) + 4, REF + "#L" + m[1])
    items = content(n, 170, 182)
    for s in items:
        if re.search("L\\d+", txt(s)):
            ln = re.search("L(\\d+)", txt(s))[1]
            link(xx(s), 162, 551, 180, REF + "#L" + ln)
    if n in custom_proof:
        return custom_proof[n]()
    h3("同一张盘上如何比较" if n == 127 else txt(h), pos + 6)
    t = body(n, pos + 9, 750)
    if n == 127:
        t = "12 月 21 日的五轮联调共用 ae3d4527… 盘。基线 D 的 UDP_STREAM 控制连接失败，TCP_STREAM 开始后宿主于第 85 秒终止运行。N、E 各完成两轮。12 月 22 日统一验收改用 9b6ad5b4… 盘，两批应分别判读。"
    if n == 147:
        t = "比较两批时分别核对内核摘要、选例、断言与终场状态。同版源码和相同镜像可以复现功能结果，两次构建仍需按各自的内核摘要保存。"
    end = para(t, L, pos + 34, 507, 744 - pos - 34, 11.6, 20)
    if n == 153:
        link(350, 471, 550, 488, 126)
    if n == 147:
        put(L, 607, "在仓库根目录执行", 10.6, "CB", B)
        outbound(423, 607, "环境与测试盘要求", RUN + "README.md", 125, B, 9.5)
        box(L, 622, 507, 101, "F0F4FC", 3)
        for j, (a, b) in enumerate(
            [
                ("核对首批", "python3 -B docs/contest/p0/verify.py"),
                ("核对复跑", "python3 -B docs/contest/p0/verify.py --rebuild"),
                ("重新构建并运行", "bash docs/contest/p0/reproduce.sh"),
            ]
        ):
            put(L + 13, 645 + j * 29, a, 9.7, "CB", N)
            put(
                L + 120,
                645 + j * 29,
                b,
                10.2,
                "Mono",
                I,
                dest=RUN + ("verify.py" if j < 2 else "reproduce.sh"),
            )
        put(
            L,
            744,
            "实跑前按说明配置两份测试盘、QEMU 数据目录、交叉工具链和离线依赖。",
            9.4,
            "CN",
            DG,
        )
    else:
        routes = {
            24: [("线程创建", 25), ("描述符表", 68), ("共享地址空间", 45)],
            59: [("历史探针与堆记录", DOC + "evidence/vm-wait.txt#L174"), ("释放与引用", 60)],
            94: [
                ("转储样本", DOC + "evidence/applications.txt#L186"),
                ("本轮 waitid10", RUN + "la.txt#L440"),
            ],
            125: [
                ("事件扫描", 122),
                ("单次通知", 123),
                ("交付路径", BASE + "compat/oscomp-runner/src/epoll.rs#L520"),
            ],
            127: [("联调对照", DOC + "evidence/integration/README.md"), ("双架构网络", 126)],
            136: [("块设备", 131), ("串口输入", 133), ("网络设备", 135)],
            151: [("来源与归属", 167), ("AI 工具记录", DOC + "appendix.md")],
            153: [
                ("首批清场", RUN + "runs.tsv"),
                ("复跑清单", RUN + "rebuild/runs.tsv"),
                ("网络记录", 126),
            ],
            155: [
                ("运行版本", DOC + "evidence/runs.tsv"),
                ("联调记录", DOC + "evidence/integration/runs.json"),
            ],
            156: [("历史记录", DOC + "evidence/applications.txt"), ("验收结果", 152)],
            162: [("Git 运行记录", DOC + "evidence/applications.txt"), ("文件系统", 64)],
            163: [("复现命令", 147), ("现有验收", 152), ("平台差异", 143)],
        }
        if n in routes and end < 675:
            rule(L, 696, R, 696)
            for j, (a, b) in enumerate(routes[n]):
                outbound(L + 173 * j, 725, a, b, 162, B, 10.1)


def other(n):
    if n == 8:
        overview()
    elif n == 10:
        vector(n, 168, 511)
        h3(body(n, 519, 534), 527)
        para(body(n, 540, 590), L, 554, 507, 29, 11.2, 18)
        vector(n, 595, 756)
        link(L, 595, R, 752, 152)
    elif n in (34, 122):
        vector(n, 174, 658)
        para(body(n, 662, 754), L, 684, 507, 64)
    elif n == 60:
        vector(n, 166, 690)
        h3(body(n, 700, 708), 701)
        para(body(n, 710, 756), L, 727, 507, 30, 11.25, 18.5)
    elif n == 148:
        vector(n, 178, 472)
        h3(body(n, 492, 504), 502)
        para(body(n, 510, 590), L, 532, 507, 66)
        h3(body(n, 640, 662), 641)
        para(body(n, 667, 740), L, 671, 507, 77)
    elif 110 <= n <= 114:
        vector(n, 175, 754)
        for q in content(n, 213, 753):
            if (265 < xx(q) < 293 or xx(q) > 510) and re.fullmatch(r"\d+(?:/\d+)?", txt(q)):
                x = 44 if xx(q) < 295 else 302
                link(
                    x,
                    yy(q) - 15,
                    x + 249,
                    yy(q) + 7,
                    BASE + "compat/oscomp-runner/src/syscall.rs#L" + txt(q).replace("/", "-"),
                )
    else:
        raise ValueError(n)


def page(n):
    head(n)
    t = body(n, 105, 169)
    if n == 60:
        t = "跟踪匿名虚拟页 V，先看读写权限和物理帧怎样改变，再比较两条路径。A 中管道仍引用原帧，B 中压缩对象已保存页内容。两种情况下，内核归还物理帧的条件不同。"
    if n in openings:
        t = openings[n]
    if n == 165:
        t = "本报告参考哈尔滨工业大学（深圳）Unicus 团队 Kairix 决赛文档的模块组织和图示方法。下表列出相应的设计主题与本队实现依据。现有资料未包含可核实的往届评委原话。"
    if n == 166:
        t = "以下按锁文件、组件清单及随仓源码区分依赖版本和使用范围。许可栏列各组件的上游声明，实际分发还要核对本地改动和所用运行库。"
    if n == 152:
        t = "首批两种架构各启动一次 QEMU，先运行 glibc，再运行 musl。每组 5 个定向 LTP 用例共记录 36 条 TPASS。两份串口最终都只余 init。同宿主复跑见第 147 页。"
    if n == 153:
        t = "四个运行环境执行相同的五项定向 LTP。先检查每个程序的名称和退出值，再核对实际断言。表中按每个目录统计，每组共 36 条，四组合计 144 条。"
    if n == 11:
        t = "代码节选固定到 3cd4c60，行号对应仓库原文件。点击代码路径可查上下文。性能数据按各次运行清单标注版本，具体实验可能早于文稿所用源码。"
    para(t, L, 125, 507, 46 if n in CODE else 37, 11.7, 19)
    if n in CODE:
        programming(n)
    elif n in (11, 31, 44, 102, 126, 149, 150, 154, 165, 166, 167):
        matrix(n)
    elif n in (8, 10, 34, 60, 122, 148, 110, 111, 112, 113, 114):
        other(n)
    else:
        proof(n)
    refbar(n)


# Experiment-specific tables and cross-references.
# Integrated editorial layer, in the original 167-page coordinate system.

evroot = root / "evidence"


def evread(name):
    return (evroot / name).read_text(encoding="utf8")


def docref(file, at=None):
    return DOC + file + ("#L" + str(at) if at else "")


def evidence(file, at=None):
    return docref("evidence/" + file, at)


def history(at):
    return docref("review-4528038.md", at)


def appendix(at):
    return docref("appendix.md", at)


def summaryline(y, title, label="", target=None):
    put(L, y, title, 11.55, "CB", N, limit=362)
    if label:
        w = min(139, wid(label, 9.1, "CN") + 14)
        outbound(R - w, y, label, target, w, DG, 9.1)


def navrow(y, targets):
    rule(L, y - 19, R, y - 19, "CFD9EF")
    for j, (label, dest) in enumerate(targets):
        w = 507 / len(targets)
        outbound(L + j * w, y + 4, label, dest, w - 7, B, 9.6)


def strip(y, rows, ht=24, sw=95, point=10.2):
    for j, row in enumerate(rows):
        key, text, *target = row
        box(L, y, sw - 1, ht - 1, "E7E9FF")
        box(L + sw, y, 507 - sw, ht - 1, "F2F5FC")
        cy = y + ht / 2 + point * 0.33
        put(L + 10, cy, key, point, "CB", "353D9F", limit=sw - 17)
        put(L + sw + 10, cy, text, point, "CN", I, limit=486 - sw)
        if target:
            link(L, y, R, y + ht - 1, target[0])
        y += ht


def lesson(y, t, a, label, to):
    summaryline(y, t, label, to)
    para(a, L, y + 23, 507, 55, 10.95, 17.6)


def front_findings():
    para(
        "两个实验说明了怎样从程序行为判断实现效果。龙芯请求睡眠 1 ms，调整唤醒时机后，单轮中位数由 9.999 ms 降至 1.203 ms。另一项回收实验中，空闲页数虽已恢复，内核堆仍多占 260 KiB，严格探针因此失败。",
        L,
        231,
        507,
        59,
        11.65,
        19.3,
    )
    outbound(L, 301, "唤醒期限与三次冷启动    031", 31, 232, B, 9.9, "CB")
    outbound(301, 301, "空闲页、堆与严格判据    059", 59, 245, B, 9.9, "CB")


openings = {
    11: "先从一个可观察的结果提出假设，再沿表中的节号查到代码和实验。源码行号固定在 3cd4c60，实验各用当批内核和测试盘。点击节号可到相应章节。",
    31: "龙芯单核 QEMU 中，请求睡眠 1 ms，刚错过一次周期检查会怎样？先比较定时策略，再固定一个内核反复冷启动。两组实验均取 nanosleep01 每档的轮内中位数，时间单位为 ms。",
    94: "子进程收到致命信号，测试程序为什么仍能退出 0？读日志前先区分三个观察者。内核记录子进程的终止原因，父进程取得等待事件，测试程序报告断言是否成立。",
    147: "E 版从 8c7db19 构建。先生成默认内核，再为双目录、三组测试单独选例。表中是首批文件 SHA-256 的前 12 位，点击运行清单可核对完整值。构建差异的对照实验见第 154 页。",
    154: "截至 3cd4c60，git rev-list --count 计得 285 个可达提交，包含合并、测试与文档。下表采用作者日期，不能据此推算验收时间或个人贡献比例。各批次另按内核摘要识别。",
    153: "每个目录里，5 个程序产生 36 条 TPASS。四组共 144 条。复核时逐项对齐断言内容、出现次数和程序返回值，才能发现计数正确却漏检的情形。",
    156: "专项能迅速定位短写或阻塞，整盘运行还能暴露执行次序和长时间占用的影响。下面先保留 A 版的整盘失败，再看另一次历史实验中，选择性能指标怎样改变结论。",
}


def guide():
    h3("先作预测，再打开记录", 537)
    for y, name, t, to, sec in [
        (568, "定时器", "一次启动内睡眠 500 次，能否预测下次启动的尾延迟？", 31, "031"),
        (600, "信号", "内核记录 136，测试程序退出 0。两者能同时成立吗？", 94, "094"),
    ]:
        box(L, y - 18, 507, 28, "F2F5FC", 2)
        put(L + 10, y, name, 10.6, "CB", "353D9F")
        put(L + 78, y, t, 10.8, "CN", I, limit=355)
        put(R - 21, y, sec, 10.8, "MB", B, "r")
        arrow(R - 11, y - 4)
        link(L, y - 18, R, y + 10, to)
    for j, paths in enumerate(
        [(18, 33, 86), (44, 61, 80), (12, 71, 106), (116, 122, 142), (151, 152, 167)]
    ):
        for k, tar in enumerate(paths):
            b = [167, 224, 255, 311]
            y = 280 + j * 47.8
            link(b[k], y - 18, b[k + 1], y + 18, tar)
    para(
        "图中的示例地址和进程号用于说明机制，实测数值以所标注的运行记录为准。代码行号直达源文件，资料摘编的 L 行号对应仓库正文。页脚的章节刻度可切换模块。",
        L,
        643,
        507,
        57,
        11.15,
        18.6,
    )
    navrow(719, [("版本索引    155", 155), ("构建清单    147", 147), ("复核命令    163", 163)])


def timer_page():
    def series(s):
        a = evread(s)
        med = [str(format(int(q) * 0.001, ".3f")) for q in re.findall(r"median (\d+)us", a)]
        it = re.findall(r"sleeping for (\d+)us (\d+) iterations", a)
        return med, it

    b, counts = series("la-period.txt")
    c0, cts = series("la-rearm.txt")
    assert cts == counts and len(b) == len(c0) == len(counts) == 7
    labels = [str(int(t) // 1000) for t, _ in counts]
    summaryline(175, "表 2-1    周期检查 B 与期限唤醒 C，各启动一次", "七档原始记录", REF + "#L476")
    top = [["请求", "迭代次数", "B  周期检查", "C  期限与重装", "B / C 判定"]]
    top.extend(
        [
            [labels[i], counts[i][1], b[i], c0[i], "失败 / 通过" if i < 5 else "通过 / 通过"]
            for i in range(7)
        ]
    )
    table(
        L,
        186,
        507,
        top,
        [0.12, 0.16, 0.22, 0.25, 0.25],
        20.3,
        10.15,
        22,
        links={(0, 2): evidence("la-period.txt", 186), (0, 3): evidence("la-rearm.txt", 186)},
    )
    para(
        "两次均用 musl。B 有 2 档达标，C 有 7 档达标。扣除请求的 1 ms 后，额外等待由 8.999 ms 降至 0.203 ms，减少约 97.7%。这个比例只针对该档的额外等待。",
        L,
        374,
        507,
        41,
        11.2,
        18,
    )
    summaryline(
        428, "表 2-2    D 版固定复建内核，分别冷启动三次", "三轮输入与摘要", evidence("runs.tsv", 6)
    )
    logs = ["la-rebuilt.txt", "la-rebuilt-2.txt", "la-rebuilt-3.txt"]
    dsets = [series(name) for name in logs]
    assert all(len(v) == 14 and cnt == counts * 2 for v, cnt in dsets)
    tab = [["请求", "glibc  1", "glibc  2", "glibc  3", "musl  1", "musl  2", "musl  3"]]
    for i, k in enumerate(labels):
        tab.append([k] + [v[i + delta] for delta in (0, 7) for v, cnt in dsets])
    orig_t = (root / "review-4528038.md").read_text("utf8").splitlines()[624:631]
    assert [[t.strip() for t in s.strip("|").split("|")] for s in orig_t] == tab[1:]
    table(
        L,
        440,
        507,
        tab,
        [0.112] + [0.148] * 6,
        20.4,
        10.1,
        22,
        links={
            (i, j + 1): evidence(logs[j % 3], (234 if j < 3 else 405) + max(0, i - 1) * 3)
            for j in range(6)
            for i in range(8)
        },
    )
    para(
        "D（ec337ec）还选了 fork 和 waitid。三次启动都先测 glibc 再测 musl，七档均达标，合计 216 条通过断言，30 次清场零残留。1 ms 档的中位数极差分别为 21 和 20 微秒，两库快慢次序随轮次改变。",
        L,
        631,
        507,
        54,
        11.1,
        17.7,
    )
    box(L, 692, 507, 52, "F0F3FF", 2)
    box(L, 692, 2.3, 52, V)
    para(
        "回到页首的问题。500 次迭代共享同一次启动，轮内中位数看不到尾部。要估计下一次启动的高分位延迟，需交替启动、控制宿主负载，并保留逐次时长。",
        L + 12,
        713,
        482,
        28,
        10.75,
        17.4,
    )


def development():
    h3("同一源码能否重建出相同的二进制？", 533)
    para(
        "D 版龙芯原件为 3,981,580 字节，复建件为 3,981,676 字节。把源码目录的绝对路径前缀控制为相同长度，再比较四份构建。四份配置相同，每个内核都含 113 处自身前缀。",
        L,
        560,
        507,
        50,
        11.1,
        17.8,
    )
    table(
        L,
        603,
        507,
        [
            ["前缀长度", "构建一 / 字节", "构建二 / 字节", "相差 / 字节"],
            ["65 字节", "3,981,676", "3,981,572", "104"],
            ["61 字节", "3,981,580", "3,981,780", "200"],
        ],
        [0.2, 0.28, 0.28, 0.24],
        21.5,
        10.3,
        23,
    )
    para(
        "每组的第二份只做构建。路径等长仍未复现文件大小，不能用路径长度解释原有的 96 字节差异。三次冷启动均使用 65 字节组的首份复建件。",
        L,
        692,
        507,
        37,
        11.05,
        17.8,
    )
    outbound(L, 739, "构建对照与配置", history(682), 200)
    outbound(319, 739, "三次冷启动实测    031", 31, 210)


# Keep the mechanism, the disproof and its reproduction route on the same spread.
def heap():
    h3("空闲页恢复，为什么严格探针仍然失败？", 477)
    para(
        "严格版的堆用量从 5833 升至 6312 KiB。子进程退出后，父进程让出 CPU 八次，仍测得 6093 KiB。扩展版在同一内核上换用另一张盘，取消原断言并请求等待 20 ms，四次追加采样均为 5831 KiB。",
        L,
        501,
        507,
        46,
        10.9,
        16.95,
    )
    summaryline(557, "从同一份源码还原两种判据", "查看重建命令", appendix(213))

    rows = [["产物", "字节", "SHA-256 前 12 位", "历史运行结果"]]
    links = {}
    for i, (binary, lab, term) in enumerate(
        [
            ("mm_retire.settled", "扩展采样", "增加延后读数，退出 0"),
            ("mm_retire.strict", "严格判据", "保留堆限额，退出 1"),
            ("mm_exec_helper", "换装辅助程序", "两份探针共用"),
        ],
        1,
    ):
        size, digest = {
            "mm_retire.strict": [
                11392,
                "70ed7b1bd4b8b2596209adf94b08a2e147f78a07886f2de852d6e1e1bf019f5a",
            ],
            "mm_retire.settled": [
                11440,
                "7852b457281963e732daae97218ce24aeada635727e8a8bbdac078da9920bb69",
            ],
            "mm_exec_helper": [
                2344,
                "b6162c4937a3103878fa8ef707a160b84cec122fd10fdeb664bb389d9be11223",
            ],
        }[binary]
        assert digest in evread("vm-wait.txt")
        rows.append([lab, f"{size:,}", digest[:12], term])
        links[(i, 0)] = evidence("mm-retire/" + ["probe.c", "strict.patch", "helper.c"][i - 1])
    table(L, 566, 507, rows, [0.233, 0.13, 0.253, 0.384], 21, 10.1, 23, [0, 3], links)
    para(
        "用 GCC 13.3.0 与 ld 2.42 重建，三个摘要与档案一致。扩展采样仍不能改判严格版。探针没有逐页解压核对。评估净收益应从归还帧的字节数中扣除新增堆占用，并验证回读内容。",
        L,
        675,
        507,
        43,
        10.7,
        16.9,
    )
    navrow(
        738,
        [
            ("堆与 ELF 摘要", evidence("vm-wait.txt", 166)),
            ("压缩区检查", evidence("mm-retire/probe.c", 245)),
            ("页面生命周期    060", 60),
        ],
    )


def signal_case():
    h3("为什么 136 和 0 可以同时出现？", 467)
    para(
        "D 版龙芯上，内核把信号 8 记为 128 + 8。父进程检查等到的 PID、信号和事件类型，五项断言都成立，测试程序便返回 0。点击任一行可核对同一段串口。",
        L,
        493,
        507,
        39,
        11.15,
        18,
    )
    strip(
        533,
        [
            ("内核", "pid 7 因信号 8 终止，exit_code = 136。", evidence("la-ltp.txt", 127)),
            (
                "父进程",
                "si_pid = 7，si_status = 8，收到 SIGCHLD 和 CLD_DUMPED。",
                evidence("la-ltp.txt", 129),
            ),
            (
                "运行器",
                "waitid10 通过 5 条断言，清场后余 0，脚本记录返回值 0。",
                evidence("la-ltp.txt", 135),
            ),
        ],
        27,
        82,
        10.55,
    )
    para(
        "另看 A 加转储补丁的探针。waitpid 状态字 0x88 的低七位为 8，0x80 是转储标志。即使 0x88 恰好等于十进制 136，也不能据此断定 D 写出了同样的 40,960 字节文件。",
        L,
        641,
        507,
        43,
        11.1,
        17.9,
    )
    navrow(
        722,
        [
            ("A 的转储样本", evidence("applications.txt", 186)),
            ("D 的父进程记录", evidence("la-ltp.txt", 127)),
            ("E 的 waitid10", RUN + "la.txt#L440"),
        ],
    )


def counterexamples():
    h3("TPASS 条数相同，验证的行为也相同吗？", 535)
    para(
        "将 fork01 的子进程 PID 断言换成第二条“退出状态为 42”，仍有两条 TPASS，却失去了对等待对象的验证。下列反例来自历史校验器的回归测试。",
        L,
        559,
        507,
        37,
        10.95,
        17.5,
    )
    strip(
        595,
        [
            (
                "重复断言",
                "比对每种断言及次数，拒绝以退出状态替代 PID。",
                docref("test_verifier.py", 108),
            ),
            (
                "同名用例",
                "把另一架构的串口放入同一组五例，仍须核对架构。",
                docref("test_verifier.py", 75),
            ),
            (
                "错置列名",
                "互换 glibc 与 musl 表头，即使数值原封不动也须拒绝。",
                docref("test_verifier.py", 169),
            ),
            (
                "缺失摘要",
                "清空第三轮串口的摘要，失去样本身份时停止比较。",
                docref("test_verifier.py", 172),
            ),
        ],
        24,
        92,
        10.3,
    )
    put(
        L,
        707,
        "每组 32 个基础会话、5 个 LTP 会话和 1 个网络脚本会话。五个网络测点共用该脚本会话。",
        10.5,
        "CN",
        I,
        limit=506,
    )
    navrow(
        743,
        [
            ("首批清场", RUN + "runs.tsv"),
            ("复跑清场", RUN + "rebuild/runs.tsv"),
            ("离线复核    163", 163),
        ],
    )


def io_pair():
    h3("单进程峰值提高，四进程总吞吐也会提高吗？", 465)
    para(
        "历史小读实验比较 e4dbb43（原）与 0efbdc4（优）。在 RV64 QEMU 10.0.2 单核、1 GiB 下，四次启动共用同一盘的快照。musl 的四个进程各用 1 MiB 文件与 1 KiB 记录。",
        L,
        491,
        507,
        50,
        11.0,
        17.7,
    )
    summaryline(552, "iozone 重读    /    kB/s，按启动顺序排列", "四轮原始对照", history(426))
    series = [["进程指标", "原 1", "优 1", "优 2", "原 2", "中位数变化"]]
    for name, y in [("最高", 450), ("最低", 451), ("合计", 452)]:
        r = [
            s.strip()
            for s in (root / "review-4528038.md")
            .read_text("utf8")
            .splitlines()[y - 1]
            .strip("|")
            .split("|")
        ]
        a, b, c0, d = map(float, r[1:5])
        assert f"{(median([b,c0])/median([a,d])-1)*100:+.2f}%" == r[-1]
        series.append([name] + r[1:5] + [r[-1]])
    table(
        L,
        565,
        507,
        series,
        [0.15, 0.164, 0.164, 0.164, 0.164, 0.194],
        21,
        9.95,
        22,
        links={
            (0, i + 1): evidence("io-" + n + ".txt", 727)
            for i, n in enumerate(["baseline-1", "candidate-1", "candidate-2", "baseline-2"])
        },
    )
    para(
        "每版先取两轮中位数。单进程最高值微升，两对合计值却都下降，四次启动不足以判断普遍收益。A 的 TCP_CRR 超时及 glibc 的 libctest 失败仍需在 E 上同盘复验，保留失败点的任务状态。",
        L,
        672,
        507,
        48,
        10.95,
        17.8,
    )
    navrow(
        742,
        [
            ("历史整盘记录", evidence("applications.txt")),
            ("小读方案", history(417)),
            ("E 的验收    152", 152),
        ],
    )


def git_case():
    h3("两个 HEAD 相同，仓库就完整了吗？", 462)
    para(
        "早期 e2bf230 在初始化时遇到 renameat2 的零标志调用返回 ENOSYS。在 A 的专用开发盘上，Git 2.49.1 从权限到清理完成了 14 个步骤。下列三层检查分别排除不同故障。",
        L,
        488,
        507,
        42,
        11.15,
        18,
    )
    strip(
        529,
        [
            (
                "能执行",
                "两个 Git 路径的模式均为 0755，还需按 PATH 启动子程序。",
                evidence("applications.txt", 8),
            ),
            (
                "能追溯",
                "源和克隆的 HEAD 均为 e63e3c84，源端父提交为 a7436aa6。",
                evidence("applications.txt", 22),
            ),
            (
                "能读回",
                "核对检出内容与历史，两端 git fsck --full --strict 均返回 0。",
                evidence("applications.txt", 30),
            ),
        ],
        29,
        81,
        10.6,
    )
    para(
        "仅比对分支尖端会漏掉缺失对象和陈旧文件。跨版本结果无法归因于单一改动。E 的原盘选例未运行 Git。复验要固定初始仓库，再在可写盘重挂、冷启动后核对持久性。",
        L,
        648,
        507,
        51,
        11.05,
        17.75,
    )
    navrow(
        727,
        [
            ("开发盘完整记录", evidence("applications.txt", 1)),
            ("盘与入口摘要", appendix(106)),
            ("同步与卸载    074", 74),
        ],
    )


def index_page():
    h3("怎样独立核对这些结论？", 538)
    para(
        "在 3cd4c60 仓库或配套证据包的根目录使用 Python 3.10 或更高版本。前两条核对 E 的记录，后两条检查历史归档与反例。均不启动来宾。",
        L,
        561,
        507,
        38,
        11.1,
        17.5,
    )
    cmds = [
        ("首批", "p0/verify.py", "四组终场", RUN + "README.md#L25"),
        ("脚本复跑", "p0/verify.py --rebuild", "另核产物", RUN + "README.md#L33"),
        ("历史归档", "verify_evidence.py", "17 批与 12 份联调", appendix(15)),
        ("反例", "test_verifier.py -v", "9 项回归", docref("test_verifier.py", 75)),
    ]
    for i, (lab, cmd, r, dest) in enumerate(cmds):
        y = 595 + 24 * i
        box(L, y, 507, 24, "F2F5FC" if i % 2 == 0 else "E9EFFF")
        put(L + 9, y + 16, lab, 10, "CB", "353D9F")
        put(L + 79, y + 16, "python3 -B docs/contest/" + cmd, 10.05, "Mono", N, limit=307)
        put(R - 9, y + 16, r, 9.85, "CN", I, "r", limit=114)
        link(L, y, R, y + 24, dest)
    put(
        L,
        715,
        "历史超时仍按失败保留。后续先复测同盘整套，再固定内存上限测多轮用量，最后单列实板时钟与模拟器的对照。",
        10.15,
        "CN",
        I,
        limit=505,
    )
    navrow(744, [("重新实跑    147", 147), ("反例    153", 153), ("下一步    164", 164)])


def scope_notes():
    h3("哪些文件仍与输入完全相同？", 540)
    para(
        "以 32cff5e 为起点，9bf2827 新增或修改 14 个 Rust 文件。逐一比对同路径 Git 对象，早期集成 e3040ac 有 8 个相同。到 D、E 及 3cd4c60，各有 2 个相同，均为 zero.rs 和 lazy_reloc.rs。内容相同可以确认沿用，作者和授权仍待核实。",
        L,
        568,
        507,
        66,
        11.1,
        18,
    )
    outbound(L, 636, "比对范围与来源线索", history(888), 213, B, 9.6)
    outbound(L + 251, 636, "三方职责与待确认项    151", 151, 248, B, 9.6)
    box(L, 656, 507, 82, "F0F3FF", 2)
    box(L, 656, 2.5, 82, V)
    para(
        "仓内附录引述的华东区域赛技术方案要求作品文档采用 CC BY-SA 4.0。成员仍需确认文档授权范围、初始上游版本、第三方代码、运行库及镜像来源，并保留复核记录。各组件的许可仅适用于相应组件。",
        L + 13,
        678,
        480,
        54,
        10.95,
        17.65,
    )
    link(L, 656, R, 738, appendix(39))


def patch_notes():
    h3("依赖版本相同，哪些行为来自本队改动？", 534)
    para(
        "0.2.0 对应 ArceOS，平台包另按锁文件核对。依赖清单中还保留了 virtio-drivers 0.7.5 这一未启用补丁。下列三处可从上游组件追到仓内改动。",
        L,
        558,
        507,
        42,
        11.05,
        17.8,
    )
    strip(
        603,
        [
            ("ext4-view", "141fddc 向 VFS 提供 inode 号与链接数，合成挂载点另核。", history(889)),
            ("fatfs", "9d95cc0 引入组件，6fdfc04 补充覆盖已有目标的重命名语义。", history(891)),
            (
                "musl",
                "保留 1.2.5 原包。RV64 构建前校验摘要，再应用四个调度接口的补丁。",
                history(890),
            ),
        ],
        30,
        95,
        10.25,
    )
    put(
        L,
        724,
        "点击各行可查改动依据。交付时应保留实际选中版本、源码位置和对应版权文件。",
        10.6,
        "CN",
        DG,
        limit=505,
    )


def ai_notes():
    h3("怎样复核工具提出的修改？", 535)
    para(
        "按候选改动选择一条可能推翻结论的输入，并保留修改前的记录。下列问题用于人工复核，仓库作者字段无法证明每位成员实际采纳了哪些生成内容。",
        L,
        561,
        507,
        40,
        11.15,
        18,
    )
    strip(
        605,
        [
            ("中断窗口", "若中断在现场保存前到达，嵌套陷入会改写哪一份寄存器？", 145),
            ("TCP 短写", "若已经发送 5 KiB 再超时，调用者会从哪个偏移继续？", 116),
            ("EXT4", "只核对读取耗时，能否发现跨空洞时返回旧数据？", REF + "#L331"),
        ],
        28,
        99,
        10.3,
    )
    para(
        "本稿由 Codex 辅助编排、绘制图解与复核记录。历史审阅另有 DeepSeek Harness 参与。工具使用过程与成员分工见第 151 页。",
        L,
        714,
        507,
        34,
        10.7,
        17.2,
    )
    link(L, 697, R, 738, 151)


matrix_tails = {11: guide, 149: ai_notes, 154: development, 166: patch_notes, 167: scope_notes}
custom_proof = {
    59: heap,
    94: signal_case,
    153: counterexamples,
    156: io_pair,
    162: git_case,
    163: index_page,
}
code_notes = {
    12: (
        "runner 先初始化进程管理器，按描述符分派读取。龙芯默认关闭逐次陷入跟踪。若文件偏移为 2，读入无效地址后，下一次读从哪里开始？历史诊断中，EFAULT 后偏移仍为 2，成功读取两字节才推进至 4。",
        "独立小读探针    /    两版各 17 项",
        history(424),
    ),
    55: (
        "RV64 专项把 64 页分入 8 条管道，迁移后翻转每段首字节，用 tee 和 splice 核对两路数据。9 轮共核对 4,718,592 字节。图中空闲页记录取自第 2 至 9 轮。首轮仍有 2,048 页净差，原因待查。",
        "对照另一项堆回收失败    059",
        59,
    ),
    71: (
        "缓存命中后先释放卷锁再复制。未命中时按范围读，最多保留 8 个读取器。另盘未写入区段读回全零。QEMU 8.2.2 单核固定指令计时包含内容核对，不能外推到真实磁盘的顺序读带宽。",
        "计时外对照    /    空洞、区段边界和文件尾",
        REF + "#L331",
    ),
    80: (
        "整文件缓存命中时按偏移切片，未命中再按范围读取。比较时要固定冷热状态、读完整文件与否及读取器淘汰次序。若只保留最快进程的数据，可能遗漏其余进程的吞吐下降。第 156 页的历史内存文件小读展示了这个差异。",
        "对照峰值和合计值    156",
        156,
    ),
}


def code_end(n, cap):
    text, label, uri = code_notes[n]
    end = para(text, L, cap + 28, 507, 53, 11.02, 17.65)
    assert end < 727, (n, end)
    outbound(L, 744, label, uri, 475, B, 9.7)


def addenda(n):
    if n == 24:
        summaryline(596, "迁移题    /    地址共享，描述符表却彼此独立", "检查 clone 标志", 25)
        para(
            "若只设置 CLONE_VM，子任务改写共享内存后关闭自己的 fd，父任务应看到新的内存值，仍能用原 fd 读取。若随后读偏移也发生变化，应继续检查两张表是否指向同一个打开对象。",
            L,
            620,
            507,
            54,
            11.1,
            18,
        )
    if n == 125:
        summaryline(
            538,
            "验证设计    /    把一次写回故障放在不同位置",
            "观察退出交付点",
            BASE + "compat/oscomp-runner/src/epoll.rs#L520",
        )
        strip(
            554,
            [
                ("第一项失败", "持续保持可读。换用合法地址重试，应能取得未交付事件。", 123),
                ("第二项失败", "若第一项已写回，先核对返回数为 1，再检查第二项能否重试。", 124),
                ("对照", "先成功交付一次性通知，保持可读且不重置。此时不应重复交付。", 122),
            ],
            33,
            108,
            10.55,
        )
        put(
            L,
            675,
            "以上为待执行的检查步骤。三次均需固定注册版本，排除删除再注册带来的新事件。",
            10.05,
            "CN",
            DG,
            limit=505,
        )
    if n == 127:
        summaryline(
            606,
            "下一次对照如何区分两项改动？",
            "同盘五轮记录",
            docref("evidence/integration/README.md", 7),
        )
        para(
            "保持盘、QEMU 选项、运行库顺序和时限不变，在基线与组合版之间补两组。第一组只开放本核中断，第二组只修阻塞发送。逐组记录连接是否建立、首次短写字节数和定时事件能否送达。",
            L,
            630,
            507,
            51,
            10.85,
            17.6,
        )
    if n == 136:
        summaryline(567, "把回环测试迁移到真实网卡，需要增加哪些观察？", "回环测点    126", 126)
        strip(
            583,
            [
                ("本机回环", "请求由本机协议栈处理。两端传输成功仍无法证明网卡中断已触发。"),
                ("外部对端", "固定报文序号，比较发包数、设备完成数、收包数和对端确认。"),
                ("中断与唤醒", "若完成数增长但应用停滞，继续检查中断确认、就绪队列与唤醒。"),
            ],
            29,
            94,
            10.4,
        )
    if n == 147:
        outbound(L, 570, "同一份源码，为什么两次构建会差 96 字节？    154", 154, 360, B, 9.8)
    if n == 151:
        summaryline(592, "一笔提交应留下哪些可复核的事实？", "分工与使用记录", appendix(51))
        para(
            "以 EXT4 范围读取为例，先从基线 0adefbc 对照 8c7db19 的源文件，再查探针、三轮原值和内容校验。由实际参与者分别确认问题定义、代码改动、工具建议的采纳或拒绝，以及复核人。",
            L,
            617,
            507,
            54,
            11.0,
            17.85,
        )
    if n == 155:
        outbound(L, 664, "B、C、D 的计时    031", 31, 165, B, 9.6)
        outbound(217, 664, "D、N、E 的联调    127", 127, 165, B, 9.6)
        outbound(390, 664, "E 的复跑    147", 147, 152, B, 9.6)
    if n in [68, 74, 109, 145]:
        label, addr = {
            68: ("偏移 2 处的错误读取与重试", history(424)),
            74: ("跨启动还需核对什么？    Git 案例    162", 162),
            109: ("短写后的重试偏移    116", 116),
            145: ("回环阻塞与中断窗口    127", 127),
        }[n]
        outbound(L, 745, label, addr, 428, B, 9.5)


# Visual style and page assembly.
def mapping(keys, values):
    a, b = keys.split(), values.split()
    assert len(a) == len(b), (len(a), len(b), a)
    return dict(zip(a, b))


def style(title, sub, swatches, primary, paper, art, code):
    inside = mapping(
        "101F41 202F49 224CCC 573DB1 465A76 526681 455875 CFD9EF F2F5FC E9EFFF E7E9FF 353D9F 8295C0 6C81B5 AC4212 FFF0E1",
        primary,
    )
    for k, v in {
        "E9F0FF": "E7E9FF",
        "E9EDFF": "E7E9FF",
        "E8EFF9": "E9EFFF",
        "F5F7FC": "F2F5FC",
        "F0F3FF": "E7E9FF",
        "F0F4FD": "E9EFFF",
        "F0F4FC": "F2F5FC",
        "FAFBFF": "F2F5FC",
        "AABBDC": "8295C0",
        "DDE4F5": "CFD9EF",
        "E9EBFF": "E7E9FF",
        "F0F4FE": "F2F5FC",
        "B4C4EB": "CFD9EF",
        "E1E8F7": "CFD9EF",
    }.items():
        inside[k] = inside[v]
    inside.update(
        mapping(
            "111F40 35466E 223966 95ABFF B2BED9 BBC9E6 FFD095 D1BBFF FFD29F 9FCAFF HOTCODE E5EAFF",
            code,
        )
    )
    cover = mapping(
        "F6F8FF 101F41 224CCC 465A76 DFE6F9 BECCEE B3C4EB 9BB1EC A9BDF1 4966CD 8B9FE5 B4C6ED", paper
    )
    cover.update(
        mapping(
            "2D53CF 193789 142F73 EDF2FF A1B7F5 8CA4EC 172D64 0B2050 111E43 496CD6 7493F1 EAC59D A2BBFF 779AE9 C9D9FF 5080FC 3051C6 1B45B2 C2CCFF E0EBFF AFC7FF 4E69EF 8A89FE 203998 283F97 F6F7FF 5277EC C0CDFF F7AA58",
            art,
        )
    )
    return dict(title=title, short=sub, swatches=swatches.split(), inner=inside, cover=cover)


# Both variants share the same semantic layers in the printed material.

fm.registerFont(TTFont("Display", str(options.display)))
core = "0B1731 334155 2563EB 6D28D9 475569 52647A 475569 D5DFF2 F6F8FD EAF2FF EFEAFF 4C37AC 93B4EE 5B77AA 5B21B6 F3EDFF"
styles = {
    "A": style(
        "银白",
        "浅色封面与源码",
        "0B1731 2563EB 4F46E5 7C3AED",
        core,
        "EEF6FF 0B1731 1F52C7 334155 D6E5FC ACC8F9 A7BDE6 8DB6F8 A2ABFC 4570EC 9071ED B1C5F0",
        "4F46E5 2544C4 402DB4 F8FBFF ABCCFF B3B6FF 15397F 10206B 2B1E78 729BFC ACBDFE FFFFFF A1B9FB 92ADFF DAEEFF 2563EB 214AD6 4127C8 BFD9FF E9F4FF DCE7FF 2563EB 7C3AED 2947B7 3932B5 FFFFFF 4068E9 E0EEFF FFFFFF",
        "F3F6FD D0DCED DFEBFF 2563EB 52647A 455D80 5933A0 5B21B6 5431A0 174DB0 0B1731 162441",
    ),
    "B": style(
        "深空",
        "深色封面与源码",
        "0B1020 60A5FA 818CF8 A78BFA",
        core,
        "0B1020 E7EDF6 93C5FD BDCBE3 1B2B4C 334674 314365 355997 4145A0 62ACFF 855AE7 2A4376",
        "2544A5 193993 301B7F BFD7FF 548DF3 7565E9 172759 0B1020 100E37 82A9FF A5BBFF FFFFFF B0D0FF 86ABFF E7EDF6 818CF8 214AD6 4A2BCC BFD9FF F4F7FF DEDEFF 2876EA 9255FA 2947B7 3932B5 FFFFFF 5B72F4 E0EEFF FFFFFF",
        "0B1020 334155 1C2E52 60A5FA 9BAEC9 AABDDD CABAFD C7AAFF BCC8FF 86C4FF FFFFFF E7EDF6",
    ),
}
for th in styles.values():
    th["inner"].update(
        {
            "E7E9FF": "EDE9FE",
            "F0F3FF": "F0EDFF",
            "E9F0FF": "E5EFFF",
            "E9EDFF": "ECECFF",
            "F0F4FD": "EDF4FF",
            "E8EFF9": "EAF1FB",
            "F5F7FC": "F7F9FD",
            "FAFBFF": "F8FAFF",
            "344785": "283B88",
            "98B0D7": "A2BDF0",
            "F6A355": "818CF8",
            "6251CF": "4F46E5",
            "38298F": "4C1D95",
        }
    )
W, H = 595, 842
hx = lambda v: HexColor("#" + v.strip("#"))
draw_box = box
draw_poly = polygon
draw_text = put


def backdrop():
    # Evaluate the CSS paint function before composition so that PDF readers do not
    # repeatedly quantize the intermediate alpha channel of each layer.
    from PIL import Image

    w, h = W, H
    xunit, yunit = sin(radians(145)), -cos(radians(145))
    size = xunit * w + yunit * h
    if ident == "A":
        knots = [(251, 253, 255), (241, 247, 255), (231, 241, 255)]
        glows = [
            (0.68, 0.88, 0.38, 0.14, (79, 70, 229)),
            (0.84, 0.07, 0.36, 0.28, (167, 139, 250)),
            (0.12, 0.05, 0.34, 0.42, (147, 197, 253)),
        ]
    else:
        knots = [(11, 16, 32)] * 3
        glows = [
            (0.45, 0.59, 0.65, 0.30, (36, 90, 230)),
            (0.84, 0.35, 0.55, 0.17, (124, 58, 237)),
            (0.08, 0.18, 0.43, 0.12, (96, 165, 250)),
        ]
    layers = [
        (px * w, py * h, hypot(max(px, 1 - px) * w, max(py, 1 - py) * h) * stop, a, cx)
        for px, py, stop, a, cx in glows
    ]
    buf = bytearray()
    for j in range(h):
        for i in range(w):
            p = (xunit * (i + 0.5) + yunit * (j + 0.5)) / size
            step = 0 if p < 0.49 else 1
            t = p / 0.49 if step == 0 else (p - 0.49) / 0.51
            red, green, blue = [s + (e - s) * t for s, e in zip(knots[step], knots[step + 1])]
            for x, y, rr, aa, (r0, g0, b0) in layers:
                dist = hypot(i + 0.5 - x, j + 0.5 - y)
                if dist >= rr:
                    continue
                a = aa * (1 - dist / rr)
                red += a * (r0 - red)
                green += a * (g0 - green)
                blue += a * (b0 - blue)
            buf.extend((round(red), round(green), round(blue)))
    c.drawImage(ImageReader(Image.frombytes("RGB", (w, h), bytes(buf))), 0, 0, W, H)


def sheet_box(x, t, w, h, fill, r=0):
    if fill == "F6F8FF" and w == W:
        return backdrop()
    if fill == "111F40" and ident == "A":
        c.saveState()
        c.setLineWidth(0.6)
        c.setStrokeColor(hx("D2DEEF"))
        c.setFillColor(col(fill))
        c.roundRect(x, H - t - h, w, h, r, stroke=1, fill=1)
        c.restoreState()
        return
    draw_box(x, t, w, h, fill, r)


def sheet_put(x, y, t, z=11, f="CN", ink="202F49", align="l", limit=None, dest=None):
    if ink == "224CCC" and pg > 1 and z < 12 and 72 < y < 748:
        ink = "1D4ED8"
    if t != "AlvenXOS" or z < 60:
        return draw_text(x, y, t, z, f, ink, align, limit, dest)
    colorlist = ["2563EB", "2563EB", "4F46E5", "7C3AED"]
    emph = "Display"
    z = 74
    tw = fm.stringWidth(t, emph, z)
    c.saveState()
    tx = c.beginText(x, H - y)
    tx.setFont(emph, z)
    tx.setTextRenderMode(7)
    tx.textOut(t)
    c.drawText(tx)
    c.linearGradient(x, H - y + 45, x + tw, H - y, [hx(o) for o in colorlist], [0, 0.38, 0.62, 1])
    c.restoreState()
    return tw


def sheet_poly(points, bg=None, fg=None, w=0.65, closed=True):
    if pg != 1 or not bg or bg not in surfaces:
        return draw_poly(points, bg, fg, w, closed)
    colors = surfaces[bg].split()
    x0 = min(p[0] for p in points)
    x1 = max(p[0] for p in points)
    y0 = H - min(p[1] for p in points)
    y1 = H - max(p[1] for p in points)
    c.saveState()
    path = c.beginPath()
    path.moveTo(points[0][0], H - points[0][1])
    for x, y in points[1:]:
        path.lineTo(x, H - y)
    path.close()
    c.clipPath(path, fill=0, stroke=0)
    c.linearGradient(x0, y0, x1, y1, [hx(h) for h in colors])
    c.restoreState()
    if fg:
        draw_poly(points, None, fg, w, closed)


box, put, polygon = sheet_box, sheet_put, sheet_poly
ident = "A"
surfaces = {
    "2D53CF": "599DFB 3258EB 4538C7" if ident == "A" else "2872DD 2A3797 4D2390",
    "EDF2FF": "E5F3FF FFFFFF CDDEFF E9E3FF" if ident == "A" else "8CBCFF EFF5FF AFA5FA",
    "172D64": "13387B 101C53 28216D" if ident == "A" else "102456 0B1020 201454",
    "5080FC": "81C0FF 5B8CFB 7764F7",
    "E0EBFF": "D1EBFF FFFFFF B4D3FF",
    "AFC7FF": "B5C8FF F4F3FF B9ABFC",
    "4E69EF": "50A9FF 2563EB 3240CA",
    "8A89FE": "817AFA 7C3AED 5724C5",
    "193789": "143D9C 2B58DF",
    "142F73": "4337D1 3924A5",
    "8CA4EC": "B7C0FD 888AE6",
    "A1B7F5": "689DF9 D4E8FF",
}

# Only the title page uses the light atmospheric surface. Dark code appears on white.
for k in ("F0F4FE", "E9EBFF"):
    styles["B"]["inner"][k] = "EDF4FF" if k == "F0F4FE" else "EFEDFF"
c.setTitle("AlvenXOS 操作系统设计报告")
c.setSubject("2026 华东区域赛 · OS 原理赛道 · 内核实现方向")
c.setAuthor("AlvenXOS")
c.setKeywords("AlvenXOS, RISC-V, LoongArch64, Rust, Linux ABI, ArceOS")
c.setViewerPreference("DisplayDocTitle", "true")
toc = TOC
starters = {n for l, heading, n in toc if l == 1 and n >= 8}
orig_head = head


def head(n):
    if n in starters:
        c.saveState()
        clip = c.beginPath()
        clip.rect(0, H - 132, W, 132)
        c.clipPath(clip, fill=0, stroke=0)
        c.linearGradient(0, H, 0, H - 118, [hx("EAF2FF"), hx("F3F6FF"), hx("FFFFFF")], [0, 0.46, 1])
        c.restoreState()
    orig_head(n)


for num in range(1, 168):
    pg = num
    active = styles["A"]["cover"] if num == 1 else styles["B"]["inner"]
    col = lambda k: hx(active.get(k, k))
    pid = f"p{num}"
    c.bookmarkPage(pid, fit="Fit")
    if num == 1:
        c.addOutlineEntry("AlvenXOS 操作系统设计报告", pid, 0)
    for idx, (level, heading, number) in enumerate(toc):
        if number != num:
            continue
        anchor = "o" + str(idx)
        c.bookmarkPage(anchor, fit="Fit")
        c.addOutlineEntry(heading, anchor, level - 1, closed=(level == 1 and num > 3))
    if num >= 8 and num != topics[parts(num)[0]][0]:
        c.addOutlineEntry("续页    " + parts(num)[1], pid, len(parts(num)[0].split(".")))
    elif 4 <= num <= 7:
        c.addOutlineEntry("目录    " + str(num - 2) + " / 5", pid, 1)
    if num == 1:
        cover()
    elif num == 2:
        abstract()
    elif num < 8:
        contents(num)
    else:
        page(num)
    addenda(num)
    c.showPage()
assert not miss, miss
c.save()
print("Composed", len(PdfReader(str(options.output)).pages), "pages, no missing glyphs.")
