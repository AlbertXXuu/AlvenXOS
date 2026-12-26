"""Regenerate the archived 4528038 figures with Python 3.9+ and Pillow 10+."""
import os
from decimal import Decimal
from functools import lru_cache
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parent
REPORT = ROOT / "review-4528038.md"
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
    f = Figure(1, "两种陷入入口，共享系统调用分派", "AlvenXOS   /   ec337ec", 773)
    for y, label in [(148, "用户态"), (259, "内核态"), (370, "内核入口"),
                     (481, "内核服务"), (607, "支撑模块"), (719, "平台与设备")]:
        f.text(31, y, label, 22, MUTED, True, "l")
    f.box(176, 118, 1050, 178, SURFACE)
    f.text(613, 148, "用户 ELF     ·     glibc / musl     ·     Git、LTP 与性能程序", 22)
    f.line(30, 196, 1050, 196, MUTED, 1)
    for left, arch, trap in [(176, "RV64", "ecall  进入     /     sret  返回"),
                             (624, "LoongArch64", "syscall  进入     /     ertn  返回")]:
        x = left + 213
        f.arrow(x, 178, x, 212)
        f.node(left, 214, 426, arch, trap)
        f.arrow(x, 304, x, 338)
    f.box(176, 340, 1050, 400, INDIGO)
    f.text(613, 370, "runner    ·    ELF 装载   /   Linux ABI 分派   /   用户内存检查与错误返回", 22, WHITE, True)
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
    f = Figure(6, "只读根盘上的 Git 如何写入对象库", "RV64   /   7a031a6   /   开发盘", 615)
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
    f = Figure(10, "睡眠按期唤醒，调度保留 100 Hz 相位", "龙芯   /   时序示意", 656)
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
    f.text(1003, 229, "检查到期任务与调度时点", 20, DEEP_VIOLET, True, "r")
    f.text(due + 12, 337, "唤醒中断", 20, BLUE, True, "l")
    f.text(1003, 337, "调度时点", 20, INK, True, "r")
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
    # Section 6.1 also contains D's three-boot table. Only B/C feed figure 14.
    header = "| 请求 ms | 样本数 | B RV64 中位数 ms | B 龙芯中位数 ms | C 重装后龙芯中位数 ms | B 龙芯 | C 龙芯 |"
    section = REPORT.read_text(encoding="utf-8").split(header, 1)[1].split("\n\n", 1)[0]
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
    f = Figure(14, "七档睡眠请求的额外等待时间", "龙芯   /   musl   /   单轮", 685)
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


def paired(number, title, version, name, lanes, rows, conclusion):
    """Parallel paths. Each row is a step, read down a column."""
    height = 236 + 111 * len(rows)
    f = Figure(number, title, version, height)
    for i, (x, bg, fg) in enumerate([(30, SKY, BLUE), (554, LILAC, DEEP_VIOLET)]):
        f.text(x + 248, 129, lanes[i], 23, fg, True)
        for j, row in enumerate(rows):
            y = 163 + j * 111
            if j:
                f.arrow(x + 248, y - 21, x + 248, y - 2, fg)
            f.node(x, y, 496, *row[i], bg, fg)
    f.text(540, height - 41, conclusion, 21, INK, True)
    f.save(name)


def sequence(number, title, version, name, actors, events, result):
    """A local box denotes a state check. Arrows cross object boundaries."""
    f = Figure(number, title, version, 280 + len(events) * 77)
    centers = (201, 540, 879)
    for x, actor in zip(centers, actors):
        f.box(x - 156, 121, x + 156, 175, INK)
        f.text(x, 148, actor, 22, WHITE, True)
        f.line(x, 175, x, 197 + 77 * len(events), LINE, 3)
    for i, (src, dst, text) in enumerate(events):
        y = 226 + 77 * i
        x1, x2 = centers[src], centers[dst]
        if src == dst:
            f.box(x1 - 152, y - 24, x1 + 152, y + 24, LILAC)
            f.text(x1, y, text, 20, DEEP_VIOLET, True)
        else:
            f.arrow(x1, y + 12, x2, y + 12, BLUE)
            f.text((x1 + x2) / 2, y - 10, text, 20, BLUE, True)
        f.text(32, y, str(i + 1), 17, MUTED)
    f.text(540, 234 + 77 * len(events), result, 21, INK, True)
    f.save(name)


def process_figures():
    paired(2, "同一条系统调用的两种入口", "ec337ec   /   用户态陷入", "traps",
           ("RV64", "LoongArch64"), [
               (("ecall", "sscratch 换栈，保存 sepc"),
                ("syscall", "PRMD.PPLV 分流，保存 ERA")),
               (("切换内核地址空间", "写 satp，执行 sfence.vma"),
                ("恢复内核运行环境", "直接映射窗口，取任务内核栈")),
               (("分派旧式 clone", "第 4 参数 tls，第 5 参数 child_tid"),
                ("分派旧式 clone", "第 4 参数 child_tid，第 5 参数 tls")),
               (("sret", "恢复用户 satp 与用户寄存器"),
                ("ertn", "恢复 PGDL、ERA 与 PRMD")),
           ], "共用的陷入帧约定    ·    x[17] 保存调用号，x[10…15] 保存参数")
    paired(3, "共享资源与退出记录的归属", "ec337ec   /   任务生命周期", "lifetime",
           ("进程式创建", "线程式创建"), [
               (("新建线程组", "子进程的 TID 与 TGID 相同"),
                ("CLONE_THREAD", "新 TID，沿用原 TGID")),
               (("独立地址空间", "私有页按条件共享，写时复制"),
                ("共享地址空间", "每个线程保留独立陷入现场")),
               (("组长退出", "若还有成员，保留退出记录"),
                ("非组长退出", "移出成员集合，自行回收 PCB")),
               (("组空且组长已退出", "父进程可取得终止状态"),
                ("不独立交给父进程 wait", "线程库可通过清零 TID 字完成会合")),
           ], "父进程用 WNOWAIT 可观察事件并保留记录，消费式等待才将其取走")


def memory_figures():
    f = Figure(4, "私有可写页在首次写入时分离", "ec337ec   /   4 KiB", 557)
    for x, heading in [(30, "fork 完成后"), (561, "子进程写入后")]:
        f.text(x, 134, heading, 24, INK, True, "l")
        f.node(x, 179, 222, "父 PTE", "只读，保留 COW")
        f.node(x, 329, 222, "子 PTE", "只读，保留 COW" if x == 30 else "可写，清除 COW",
               LILAC, DEEP_VIOLET)
        if x == 30:
            f.node(x + 300, 254, 186, "物理帧 F", "父子共享", SURFACE, INK)
            f.arrow(x + 222, 224, x + 299, 281, BLUE)
            f.arrow(x + 222, 374, x + 299, 317, VIOLET)
        else:
            f.node(x + 300, 179, 186, "原帧 F", "内容不变", SURFACE, INK)
            f.node(x + 300, 329, 186, "新帧 F′", "写入副本", LILAC, DEEP_VIOLET)
            f.arrow(x + 222, 224, x + 299, 224, BLUE)
            f.arrow(x + 222, 374, x + 299, 374, VIOLET)
    f.line(538, 129, 538, 421, LINE)
    f.box(30, 453, 1050, 533, SKY)
    f.text(540, 478, "父子 VMA 均允许写入，PTE 暂时撤去写权限。", 22, BLUE, True)
    f.text(540, 509, "分配新帧失败时保留原映射，不向共享帧开放写权限。", 20, INK)
    f.save("cow")
    sequence(5, "写者退出后，谁还持有这 64 页", "RV64   /   e2a7650", "pinned",
             ("子进程", "管道中的页引用", "父进程"), [
                 (0, 0, "锁定 256 KiB 源区"),
                 (0, 1, "vmsplice 分给 8 条管道"),
                 (0, 0, "等长迁移，改 8 个字节"),
                 (0, 2, "解除映射并退出，父进程等待返回"),
                 (1, 1, "保留固定引用"),
                 (1, 2, "tee 与 splice 交付两份数据"),
                 (2, 2, "逐字节核对并检查 EOF"),
             ], "第 2–9 轮空闲页数    253,712  →  253,648  →  253,712    ·    首轮另计")


def files_figures():
    f = Figure(7, "三个描述符，两次打开，一个文件", "ec337ec   /   示例", 550)
    for x, title in zip((153, 527, 908), ("FdTable 槽位", "共享偏移和打开状态", "覆盖层对象")):
        f.text(x, 139, title, 23, INK, True)
    for i, (label, desc) in enumerate([("fd 3", "首次 open"), ("fd 7", "复制 fd 3"), ("fd 8", "再次 open")]):
        top = 177 + i * 107
        f.node(30, top, 246, label, desc)
        f.arrow(276, top + 45, 375, [251, 306, 436][i], BLUE)
    f.node(377, 233, 300, "打开对象 A", "读满 100 B 后偏移为 100", LILAC, DEEP_VIOLET)
    f.node(377, 391, 300, "打开对象 B", "尚未读，偏移为 0", LILAC, DEEP_VIOLET)
    f.node(775, 303, 272, "RegularFile", "同一文件内容", SURFACE, INK)
    f.arrow(677, 278, 774, 325, VIOLET)
    f.arrow(677, 436, 774, 369, VIOLET)
    f.text(540, 516, "unlink 移除名称。已有打开引用仍然存活，关闭一个槽位不会撤销其他引用。", 21)
    f.save("fd")
    sequence(8, "读者准备睡眠时，写者先送来数据", "ec337ec   /   一种交错", "pipe",
             ("读者", "管道缓冲与代数", "写者"), [
                 (1, 0, "先读 g，锁内发现缓冲空"),
                 (0, 0, "释放缓冲锁"),
                 (2, 1, "提交字节，代数变为 g + 1"),
                 (2, 2, "通知时尚无等待读者"),
                 (0, 0, "持等待队列锁复核 g"),
                 (0, 1, "代数已变，跳过睡眠重查"),
             ], "代数变化只提示重新检查，数据可能已被其他读者取走。")


def io_chart():
    data = REPORT.read_text(encoding="utf-8").split("| 测点 | glibc 优化前", 1)[1]
    rows = [r.strip("|").split("|") for r in data.splitlines()[2:9]]
    f = Figure(9, "单进程最高吞吐的变化", "RV64   /   iozone   /   ABBA", 692)
    f.text(30, 141, "相对优化前的变化率（%）", 21, INK, True, "l")
    f.text(833, 141, "glibc  ●", 22, BLUE, True)
    f.text(984, 141, "musl  ■", 22, DEEP_VIOLET, True)
    for n in range(0, 13, 2):
        x = 160 + 49 * n
        f.line(x, 204, x, 590, LINE)
        f.text(x, 181, str(n), 20, MUTED)
    for i, row in enumerate(rows):
        y = 233 + 54 * i
        f.text(30, y, row[0].strip(), 22, INK, True, "l")
        for j, color in enumerate([BLUE, VIOLET]):
            n = float(row[3 + j * 3].strip().rstrip("%"))
            if not 0 <= n <= 12:
                raise ValueError("Revisit iozone axis bounds")
            h, x = y - 8 + 16 * j, 160 + n * 49
            f.line(160, h, x, h, color, 4)
            if j:
                f.d.rectangle(px(x - 5, h - 5, x + 5, h + 5), color)
            else:
                f.d.ellipse(px(x - 6, h - 6, x + 6, h + 6), color)
            f.text(833 + 151 * j, y, f"+{n:.2f}%", 21, DEEP_VIOLET if j else BLUE, True)
    f.box(30, 612, 1050, 670, SURFACE)
    f.text(540, 641, "换用父进程合计吞吐，musl 重读下降 2.12%，fread 下降 0.81%。", 22, INK, True)
    f.save("iozone")


def timing_figures():
    f = Figure(11, "跨过三个周期，上层只收到一次通知", "ec337ec   /   源码推演", 478)
    for n in range(0, 46, 5):
        x = 102 + 20 * n
        f.text(x, 151, str(n), 21, MUTED)
        f.line(x, 182, x, 260, LINE, 1)
    f.line(102, 221, 1002, 221, MUTED, 2)
    for n in (10, 20, 30):
        x = 102 + 20 * n
        f.d.rectangle(px(x - 7, 214, x + 7, 228), VIOLET)
    f.d.ellipse(px(793, 212, 811, 230), BLUE)
    f.line(902, 194, 902, 248, INK, 4)
    f.text(1031, 151, "ms", 18, MUTED)
    f.text(502, 285, "三个调度时点", 20, DEEP_VIOLET, True)
    f.text(799, 285, "IRQ", 20, BLUE, True)
    f.text(924, 285, "下一时点", 20, INK, True)
    f.node(30, 325, 303, "35 ms 处理 IRQ", "原 next_tick = 10 ms")
    f.node(381, 325, 316, "推进 3 个周期", "next_tick = 40 ms", LILAC, DEEP_VIOLET)
    f.node(745, 325, 305, "返回 true 一次", "调用一次调度 tick", SURFACE, INK)
    f.arrow(334, 370, 380, 370)
    f.arrow(698, 370, 744, 370)
    f.save("late-irq")
    sequence(12, "通知与超时同时命中一次等待", "同一阻塞期   /   可能交错", "wakeup",
             ("定时回调", "任务状态与运行队列", "队列通知"), [
                 (0, 0, "票号匹配，准备唤醒"),
                 (2, 1, "先尝试解除阻塞"),
                 (1, 1, "Blocked → Ready 成功"),
                 (1, 1, "完成切换后入队一次"),
                 (0, 1, "再尝试同一状态转换"),
                 (1, 1, "已非 Blocked，跳过"),
             ], "先通过票号检查并不预留运行队列位置。重新阻塞后的跨核交错需要另验。")
    sequence(13, "一次浮点异常如何成为可等待的退出事件", "龙芯   /   A 加转储补丁", "core",
             ("来宾探针", "异常与转储路径", "父进程"), [
                 (0, 1, "浮点除法触发 ECODE 18"),
                 (1, 1, "登记 SIGFPE"),
                 (1, 1, "核对身份、可转储性和限额"),
                 (1, 1, "写出 40,960 B ELF core"),
                 (1, 2, "发布带转储标志的状态"),
                 (2, 2, "核对信号和转储标志"),
             ], "QEMU 探针观察    ·    waitid 见 CLD_DUMPED 与 SIGFPE，waitpid 状态字为 136")


if __name__ == "__main__":
    architecture()
    process_figures()
    memory_figures()
    git_io()
    files_figures()
    io_chart()
    deadlines()
    timing_figures()
    sleep_chart()
