#!/usr/bin/env bash
# 把你自己写的 C 程序"塞"进 sd 卡镜像，让内核在启动后自动运行它。
#
#   ./compat/tools/probe_kernel.sh mytest.c        # 注入 + 跑 QEMU + 抓输出
#   ./compat/tools/probe_kernel.sh --restore       # 还原镜像里被替换的原始测试
#
# 原理：oscomp-runner 的 test_runner 会按固定清单依次运行
#       /glibc/basic/<name>，清单第一个就是 brk。所以只要把 brk 这个槽位
#       换成你的程序，内核启动约 0.3s 后就会执行它（不需要改内核源码、
#       不需要重新编译 kernel-rv）。
#
# 环境变量：LOG=...（串口日志路径）、TIMEOUT=...（QEMU 超时秒数）、BIN=...（编译产物路径）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
IMG="$ROOT/sdcard-rv.img"
KERNEL="$ROOT/kernel-rv"
SLOT="/glibc/basic/brk"
BACKUP="/tmp/oscomp_slot_brk.orig"
LOG="${LOG:-/tmp/oscomp_probe.log}"
TIMEOUT="${TIMEOUT:-40}"
CC="${CC:-riscv64-linux-gnu-gcc}"

dbg() { debugfs -w -R "$1" "$IMG" >/dev/null 2>&1; }

restore() {
    [[ -f "$BACKUP" ]] || { echo "no backup at $BACKUP" >&2; exit 1; }
    cp "$BACKUP" /tmp/.oscomp_restore_brk
    dbg "rm $SLOT"
    dbg "write /tmp/.oscomp_restore_brk $SLOT"
    dbg "sif $SLOT mode 0100755"
    rm -f /tmp/.oscomp_restore_brk
    echo "restored $SLOT from $BACKUP ($(stat -c%s "$BACKUP") bytes)"
}

if [[ "${1:-}" == "--restore" ]]; then
    restore
    exit 0
fi

SRC="${1:-}"
if [[ -z "$SRC" ]]; then
    echo "usage: $0 <probe.c> | --restore" >&2
    exit 1
fi
[[ -f "$SRC" ]] || { echo "no such source: $SRC" >&2; exit 1; }
[[ -f "$IMG" ]] || { echo "missing image: $IMG (run 'make download-img-rv')" >&2; exit 1; }
[[ -f "$KERNEL" ]] || { echo "missing kernel: $KERNEL (run 'make kernel-rv')" >&2; exit 1; }

BIN="${BIN:-/tmp/oscomp_probe.elf}"
# 静态链接！镜像里的 glibc 是 2.35，宿主编译器的动态链接会要求更新的符号版本
"$CC" -static -O2 -o "$BIN" "$SRC"

if [[ ! -f "$BACKUP" ]]; then
    debugfs -R "dump $SLOT $BACKUP" "$IMG" >/dev/null 2>&1
    echo "backup original $SLOT -> $BACKUP ($(stat -c%s "$BACKUP") bytes)"
fi

cp "$BIN" /tmp/.oscomp_probe_brk
dbg "rm $SLOT"
dbg "write /tmp/.oscomp_probe_brk $SLOT"
dbg "sif $SLOT mode 0100755"
rm -f /tmp/.oscomp_probe_brk
echo "injected $(stat -c%s "$BIN") bytes into $SLOT"

rm -f "$LOG"
timeout "$TIMEOUT" qemu-system-riscv64 \
    -machine virt -kernel "$KERNEL" -m 512M -smp 1 -bios default \
    -drive file="$IMG",if=none,format=raw,id=x0 \
    -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 \
    -no-reboot -device virtio-net-device,netdev=net -netdev user,id=net \
    -rtc base=utc -display none -monitor none -serial "file:$LOG" >/dev/null 2>&1 || true

CLEAN="$(mktemp)"
sed 's/\x1b\[[0-9;]*m//g' "$LOG" | tr -d '\r' > "$CLEAN"

echo "===== 用户程序输出（截取 Testing brk 之后、去掉内核日志行） ====="
awk '/Testing brk :/ {f=1} f' "$CLEAN" | grep -avE '^\[ *[0-9]+\.[0-9]+' | grep -avE '^(####|  Running|  Waiting|$)' | head -60 || true
echo "===== 内核判定 ====="
grep -aE 'Fatal signal|Page fault|\[PASS\] brk|\[FAIL\] brk' "$CLEAN" || echo "(no verdict for brk)"
rm -f "$CLEAN"

echo
echo "完整日志: $LOG    还原镜像: $0 --restore"
