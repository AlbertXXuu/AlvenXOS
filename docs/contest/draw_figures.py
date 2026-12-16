"""Regenerate the design-report figures with Python 3.9+ and Pillow 10+."""
import os
from decimal import Decimal
from functools import lru_cache
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent
REPORT = ROOT / "design-report.md"
OUT = ROOT / "figures"
W, SCALE = 1080, 3
# AlvenX source palette and evidence visualization, revision 2026-09-05.1.
INK, MUTED, LINE = "#0B1731", "#52647A", "#DCE8F7"
BLUE, INDIGO, VIOLET, DEEP_VIOLET = "#2563EB", "#4F46E5", "#7C3AED", "#6D28D9"
WHITE, SKY, LILAC, SURFACE = "#FFFFFF", "#EEF6FF", "#EDE9FE", "#F5F8FE"
GRID, CONNECTOR = "#E7EDF6", "#94A3B8"


@lru_cache(None)
def font(size, bold):
    suffix = "Bold" if bold else "Regular"
    names = [
        os.environ.get("ALVEN_FONT_BOLD" if bold else "ALVEN_FONT"),
        "msyhbd.ttc" if bold else "msyh.ttc",
        f"/usr/share/fonts/opentype/noto/NotoSansCJK-{suffix}.ttc",
        "/System/Library/Fonts/PingFang.ttc",
    ]
    for name in filter(None, names):
        try:
            return ImageFont.truetype(name, size * SCALE)
        except OSError:
            continue
    raise OSError("Set ALVEN_FONT and ALVEN_FONT_BOLD to CJK font paths")


def px(*values):
    return tuple(round(i * SCALE) for i in values)


class Figure:
    def __init__(self, number, title, version, height):
        self.im = Image.new("RGB", px(W, height), WHITE)
        self.d = ImageDraw.Draw(self.im)
        self.box(30, 24, 88, 74, BLUE)
        self.text(59, 49, f"{number:02d}", 26, WHITE, True)
        self.text(106, 49, title, 32, INK, True, "l")
        self.text(1050, 50, version, 20, MUTED, False, "r")
        self.line(30, 96, 1050, 96, LINE, 2)

    def text(self, x, y, s, size=22, color=INK, bold=False, align="m"):
        face = font(size, bold)
        l, t, r, b = self.d.textbbox((0, 0), s, font=face)
        x0 = x * SCALE - {"l": l, "m": (l + r) / 2, "r": r}[align]
        self.d.text((x0, y * SCALE - (t + b) / 2), s, color, font=face)

    def box(self, x1, y1, x2, y2, fill, stroke=None):
        self.d.rounded_rectangle(px(x1, y1, x2, y2), 9 * SCALE, fill, stroke, SCALE)

    def line(self, x1, y1, x2, y2, color=MUTED, width=2):
        self.d.line(px(x1, y1, x2, y2), color, round(width * SCALE))

    def arrow(self, x1, y1, x2, y2, color=MUTED):
        dx, dy = x2 - x1, y2 - y1
        length = (dx * dx + dy * dy) ** 0.5
        u, v = dx / length, dy / length
        x, y = x2 - 10 * u, y2 - 10 * v
        self.line(x1, y1, x, y, color, 2.3)
        self.d.polygon([px(x2, y2), px(x - v * 6, y + u * 6),
                        px(x + v * 6, y - u * 6)], color)

    def node(self, left, top, width, title, desc, bg=SKY, accent=BLUE):
        self.box(left, top, left + width, top + 90, bg)
        self.text(left + width / 2, top + 28, title, 24, accent, True)
        self.text(left + width / 2, top + 63, desc, 20)

    def save(self, name):
        OUT.mkdir(exist_ok=True)
        h = self.im.height // SCALE
        size = (2 * W, 2 * h)
        self.im.resize(size, Image.Resampling.HAMMING).save(OUT / (name + ".png"))


def architecture():
    f = Figure(1, "两种陷入入口，共用一套 Linux ABI", "AlvenXOS   /   ec337ec", 773)
    for y, label in [(148, "用户程序"), (259, "架构入口"), (370, "兼容层"),
                     (481, "内核服务"), (607, "支撑模块"), (719, "平台与设备")]:
        f.text(31, y, label, 22, MUTED, True, "l")
    f.box(176, 118, 1050, 178, SURFACE)
    f.text(613, 148, "runner 装载用户 ELF     ·     glibc / musl     ·     Git、LTP 与性能程序", 22)
    for left, arch, trap in [(176, "RV64", "ecall  进入     /     sret  返回"),
                             (624, "LoongArch64", "syscall  进入     /     ertn  返回")]:
        x = left + 213
        f.arrow(x, 178, x, 212)
        f.node(left, 214, 426, arch, trap)
        f.arrow(x, 304, x, 338)
    f.box(176, 340, 1050, 400, INDIGO)
    f.text(613, 370, "Linux ABI     /     系统调用分派、用户内存检查与错误返回", 24, WHITE, True)
    services = [
        ("进程管理", "线程组、信号与等待", "axmm  /  axtask", "地址空间与每核队列"),
        ("文件系统", "描述符、路径与挂载", "EXT4  /  memfs", "另有 VFAT 与 ext2 后端"),
        ("网络", "套接字与就绪通知", "axnet  /  smoltcp", "协议栈与数据收发"),
    ]
    for i, (title, role, module, desc) in enumerate(services):
        left = 176 + 296 * i
        x = left + 141
        f.arrow(x, 400, x, 434)
        f.node(left, 436, 282, title, role, LILAC, DEEP_VIOLET)
        f.arrow(x, 526, x, 560)
        f.node(left, 562, 282, module, desc, SURFACE, INK)
    f.line(176, 673, 1050, 673, LINE)
    f.box(176, 688, 1050, 750, SKY)
    f.text(613, 719, "axhal  /  axdriver      ·      VirtIO 块盘与网卡      ·      RV64 MMIO  /  龙芯 PCI", 21, BLUE, True)
    f.save("architecture")


def git_io():
    f = Figure(2, "只读根盘上的 Git 如何写入对象库", "RV64   /   7a031a6   /   开发盘", 615)
    f.text(31, 139, "01   载入程序", 23, BLUE, True, "l")
    f.text(1050, 139, "整盘挂载失败后再尝试 /dev/vda1", 20, MUTED, False, "r")
    f.node(30, 171, 294, "VirtIO 块盘", "DiskRegion")
    f.node(393, 171, 294, "只读 EXT4", "myfs 选择根文件系统")
    f.node(756, 171, 294, "ELF 装载器", "/usr/bin/git")
    f.arrow(324, 216, 391, 216, BLUE)
    f.arrow(687, 216, 754, 216, BLUE)
    f.arrow(903, 261, 903, 350)
    f.text(31, 316, "02   发布文件", 23, DEEP_VIOLET, True, "l")
    f.text(540, 316, "检查挂载边界与目标是否存在", 20, MUTED)
    f.node(756, 352, 294, "Git 创建临时文件", "renameat / renameat2", LILAC, DEEP_VIOLET)
    f.node(393, 352, 294, "sys_renameat", "路径解析与后端选择", LILAC, DEEP_VIOLET)
    f.node(30, 352, 294, "/tmp  ·  memfs", "在内存中更新目录项", LILAC, DEEP_VIOLET)
    f.arrow(756, 397, 689, 397, VIOLET)
    f.arrow(393, 397, 326, 397, VIOLET)
    f.line(30, 474, 1050, 474, LINE)
    f.text(31, 511, "03   同次启动验证", 23, INK, True, "l")
    f.text(1050, 511, "14 / 14 步退出为 0", 21, BLUE, True, "r")
    f.box(30, 539, 1050, 598, SURFACE)
    f.text(540, 568, "两次提交     →     默认本地克隆     →     核对检出内容     →     两库 fsck --full --strict", 22)
    f.save("git-io")


def deadlines():
    f = Figure(3, "短睡眠提前唤醒，调度仍按 100 Hz 记账", "龙芯   /   时序示意", 656)
    f.text(31, 135, "假设线程在 1 ms 时请求睡眠 1 ms，目标时刻为 2 ms。", 22, INK, False, "l")
    f.text(1050, 135, "单调时钟  /  ms", 20, MUTED, False, "r")
    x0, step = 240, 78
    for i in range(11):
        x = x0 + step * i
        f.text(x, 192, str(i), 20, INK if i in (0, 1, 2, 10) else MUTED)
        f.line(x, 213, x, 397, LINE, 1)
    start, due, tick = x0 + step, x0 + 2 * step, x0 + 10 * step
    for y, title, sub, color, end in [(257, "B   周期检查", "5be8c3c", VIOLET, tick),
                                      (366, "D   最近期限", "ec337ec", BLUE, due)]:
        f.text(31, y - 12, title, 22, DEEP_VIOLET if end == tick else BLUE, True, "l")
        f.text(31, y + 19, sub, 19, MUTED, False, "l")
        f.line(x0, y, tick, y, MUTED)
        if end == tick:
            for x in range(start, end, 16):
                f.line(x, y, min(x + 4, end), y, color, 7)
        else:
            f.line(start, y, end, y, color, 7)
        f.d.ellipse(px(start - 7, y - 7, start + 7, y + 7), WHITE, color, 3 * SCALE)
        f.d.ellipse(px(end - 8, y - 8, end + 8, y + 8), color)
    for y in range(211, 355, 12):
        f.line(due, y, due, y + 6, INDIGO, 2)
    f.text(due + 12, 229, "到期", 20, INDIGO, True, "l")
    f.text(1003, 229, "检查到期任务并记账", 20, DEEP_VIOLET, True, "r")
    f.text(due + 12, 337, "唤醒中断", 20, BLUE, True, "l")
    f.text(1003, 337, "调度记账", 20, INK, True, "r")
    f.line(tick, 355, tick, 377, INK, 4)
    f.line(30, 424, 1050, 424, LINE)
    f.text(31, 464, "返回用户态前的同周期检查", 23, INK, True, "l")
    f.text(1050, 464, "目标取本核最早唤醒时刻与 next_tick 的较早者", 20, MUTED, False, "r")
    f.node(30, 501, 320, "定时器仍使能", "保持当前倒计时", SURFACE, INK)
    f.node(369, 501, 330, "已停用，IRQ 待处理", "交给原中断入口", SURFACE, INK)
    f.node(718, 501, 332, "已停用，无待处理 IRQ", "按原相位重装 TCFG", SKY, BLUE)
    f.text(31, 623, "粗线标出从请求到检查的时间。实际返回还受中断处理和调度延迟影响。", 19, MUTED, False, "l")
    f.save("deadlines")


def sleep_data():
    # A single source of truth for the figure and its accessible data table.
    section = REPORT.read_text(encoding="utf-8").split("### 6.1 ", 1)[1].split("### 6.2 ", 1)[0]
    rows = []
    for line in section.splitlines():
        if not line.startswith("|"):
            continue
        cells = [v.strip() for v in line.strip("|").split("|")]
        if cells[0].isdigit():
            req, _, _, b, c, before, after = cells
            rows.append((req, Decimal(b) - Decimal(req), Decimal(c) - Decimal(req),
                         before, after))
    if len(rows) != 7 or any(not 0 <= v <= 11 for row in rows for v in row[1:3]):
        raise ValueError("Check section 6.1, axis range and row count")
    return rows


def sleep_chart():
    rows = sleep_data()
    f = Figure(4, "七档睡眠请求的额外等待时间", "龙芯   /   musl   /   单轮", 685)
    f.text(31, 137, "额外等待 = 实测睡眠中位数 − 请求时长", 22, INK, False, "l")
    f.text(1050, 137, "LTP nanosleep01    ·    单位 ms", 20, MUTED, False, "r")
    f.text(34, 202, "请求", 21, INK, True, "l")
    x0, step = 132, 55
    for n in range(0, 11, 2):
        x = x0 + step * n
        f.text(x, 202, str(n), 20, MUTED)
        f.line(x, 230, x, 582, LINE, 1.5)
    f.text(837, 202, "B  周期", 21, DEEP_VIOLET, True)
    f.text(990, 202, "C  重装后", 21, BLUE, True)
    f.line(30, 227, 1050, 227, LINE)
    for i, (req, b, c, _, _) in enumerate(rows):
        y = 253 + 50 * i
        f.text(81, y, req, 22, INK, True, "r")
        xb, xc = x0 + step * float(b), x0 + step * float(c)
        f.line(x0, y, x0 + step * 11, y, GRID, 1)
        # Offset the symbols only if they would overlap at this scale.
        dy = 6 if abs(xb - xc) < 15 else 0
        f.line(xb, y - dy, xc, y + dy, CONNECTOR, 3)
        f.d.rectangle(px(xb - 6, y - dy - 6, xb + 6, y - dy + 6), VIOLET)
        f.d.ellipse(px(xc - 7, y + dy - 7, xc + 7, y + dy + 7), BLUE, WHITE, SCALE)
        f.text(837, y, f"{b:.3f}", 22, DEEP_VIOLET, True)
        f.text(990, y, f"{c:.3f}", 22, BLUE, True)
    f.line(30, 588, 1050, 588, LINE)
    b_pass = sum(row[3] == "TPASS" for row in rows)
    c_pass = sum(row[4] == "TPASS" for row in rows)
    f.d.rectangle(px(32, 622, 46, 636), VIOLET)
    f.text(60, 629, f"B   固定周期     {b_pass}/7 档通过", 21, DEEP_VIOLET, True, "l")
    f.d.ellipse(px(383, 621, 399, 637), BLUE)
    f.text(413, 629, f"C   重装保护     {c_pass}/7 档通过", 21, BLUE, True, "l")
    f.text(1050, 629, "逐档结论取自 LTP", 20, MUTED, False, "r")
    f.save("sleep-overrun")


if __name__ == "__main__":
    architecture()
    git_io()
    deadlines()
    sleep_chart()
