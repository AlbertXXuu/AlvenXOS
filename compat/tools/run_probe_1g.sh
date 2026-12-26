#!/usr/bin/env bash
# 把一个小 C 程序注入 `/glibc/basic/brk` 槽位并在 QEMU 里自动运行。
#
# 与 probe_kernel.sh 的区别：内存必须给 1G（platconfig 里
# `phys-memory-size = 0x4000_0000`，给少了内核在清零页时就会 store fault）。
#
#   ./compat/tools/run_probe_1g.sh compat/tools/probes/min_fork.c
#   TIMEOUT=90 ./compat/tools/run_probe_1g.sh compat/tools/probes/min_fork.c
#   ./compat/tools/run_probe_1g.sh --restore
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
IMG="${IMG:-$ROOT/sdcard-rv.img}"
KERNEL="${KERNEL:-$ROOT/kernel-rv}"
SLOT="/glibc/basic/brk"
BACKUP="${BACKUP:-/tmp/oscomp_slot_brk.orig}"
LOG="${LOG:-/tmp/oscomp_probe.log}"
TIMEOUT="${TIMEOUT:-45}"
CC="${CC:-riscv64-linux-gnu-gcc}"

dbg() { debugfs -w -R "$1" "$IMG" >/dev/null 2>&1; }

if [[ "${1:-}" == "--restore" ]]; then
    [[ -f "$BACKUP" ]] || { echo "no backup at $BACKUP" >&2; exit 1; }
    dbg "rm $SLOT"
    dbg "write $BACKUP $SLOT"
    dbg "sif $SLOT mode 0100755"
    echo "restored $SLOT from $BACKUP ($(stat -c%s "$BACKUP") bytes)"
    exit 0
fi

SRC="${1:-}"
[[ -f "$SRC" ]] || { echo "usage: $0 <probe.c> | --restore" >&2; exit 1; }
[[ -f "$IMG" && -f "$KERNEL" ]] || { echo "missing $IMG or $KERNEL" >&2; exit 1; }

BIN=/tmp/oscomp_probe.elf
"$CC" -static -O2 -o "$BIN" "$SRC"

if [[ ! -f "$BACKUP" ]]; then
    debugfs -R "dump $SLOT $BACKUP" "$IMG" >/dev/null 2>&1
    echo "backup original $SLOT -> $BACKUP ($(stat -c%s "$BACKUP") bytes)"
fi

dbg "rm $SLOT"
dbg "write $BIN $SLOT"
dbg "sif $SLOT mode 0100755"
echo "injected $(stat -c%s "$BIN") bytes into $SLOT"

rm -f "$LOG"
timeout "$TIMEOUT" qemu-system-riscv64 \
    -machine virt -kernel "$KERNEL" -m 1G -smp 1 -bios default \
    -drive "file=$IMG,if=none,format=raw,id=x0" \
    -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 \
    -no-reboot -device virtio-net-device,netdev=net -netdev user,id=net \
    -rtc base=utc -display none -monitor none -serial "file:$LOG" >/dev/null 2>&1 || true

CLEAN="$(mktemp)"
sed 's/\x1b\[[0-9;]*m//g' "$LOG" | tr -d '\r' >"$CLEAN"

echo "===== 用户程序输出（Testing brk 之后） ====="
awk '/Testing brk :/ {f=1} f' "$CLEAN" \
    | grep -avE '^\[ *[0-9]+\.[0-9]+' \
    | grep -avE '^(####|  Running|  Waiting|$)' \
    | head -80 || true

echo "===== 内核判定 / 异常 ====="
grep -aE 'Fatal signal|Page fault|panic|PANIC|\[PASS\] brk|\[FAIL\] brk|\[SKIP\]' "$CLEAN" | head -20 \
    || echo "(no verdict for brk)"
rm -f "$CLEAN"
