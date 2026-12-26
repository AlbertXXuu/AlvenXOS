#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ARCEOS_DIR="$ROOT/arceos"
APP_DIR="$ROOT/compat/oscomp-runner"
ARCH="${1:-riscv64}"
TARGET="${2:-build}"
# `sched-cfs` turns on preemptive scheduling: `axtask/sched-cfs` implies
# `axtask/preempt`, so `on_timer_tick()` -> `scheduler_timer_tick()` can
# actually set `preempt_pending` and rotate tasks. Without it the system runs
# the FIFO cooperative scheduler (no time slice, `sched_yield()` only).
FEATURES="alloc,fs,myfs,paging,irq,multitask,sched-cfs"
OUT_CONFIG="$ROOT/.axconfig-${ARCH}.toml"

find_cargo() {
    local candidate
    for candidate in "${CARGO:-}" cargo /usr/bin/cargo /usr/local/bin/cargo; do
        if [[ -n "$candidate" ]] && command -v "$candidate" >/dev/null 2>&1; then
            command -v "$candidate"
            return 0
        fi
        if [[ -n "$candidate" && -x "$candidate" ]]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    return 1
}

CARGO_BIN="$(find_cargo)" || {
    echo "cargo is required to build oscomp-runner" >&2
    exit 127
}

case "$ARCH" in
    riscv64)
        PLAT_CONFIG_FILE="$ROOT/platconfig/riscv64-qemu-virt.toml"
        # QEMU `virt` exposes virtio-mmio transports on RISC-V.
        DEFAULT_BUS=mmio
        ;;
    loongarch64)
        PLAT_CONFIG_FILE="$ROOT/platconfig/loongarch64-qemu-virt.toml"
        # QEMU `virt` exposes virtio-pci devices on LoongArch64; the platform
        # config has an empty `virtio-mmio-ranges`, so MMIO probing finds
        # nothing and axfs panics with "No block device found!".
        DEFAULT_BUS=pci
        ;;
    *)
        echo "unsupported arch: $ARCH" >&2
        exit 1
        ;;
esac

# Allow an explicit override (e.g. BUS=mmio ./build_runner.sh loongarch64 build)
# but keep the per-architecture default above.
BUS="${BUS:-$DEFAULT_BUS}"
case "$BUS" in
    mmio|pci) ;;
    *)
        echo "unsupported BUS: $BUS (expected mmio or pci)" >&2
        exit 1
        ;;
esac

# 分步运行时验证的开关：`RUNNER_ONLY=basic ./build_runner.sh riscv64 build`
# 只把选中的套件/用例编进去（`test_runner::selected()` 用 `option_env!` 读它，
# cargo 会因该环境变量变化而自动重建）。留空即跑全部套件。
export RUNNER_ONLY="${RUNNER_ONLY:-}"

if [[ ! -f "$PLAT_CONFIG_FILE" ]]; then
    echo "platform config file not found: $PLAT_CONFIG_FILE" >&2
    exit 1
fi
PLAT_CONFIG="$PLAT_CONFIG_FILE"

make -C "$ARCEOS_DIR" \
    A="$APP_DIR" \
    ARCH="$ARCH" \
    BUS="$BUS" \
    LOG="${LOG:-warn}" \
    OUT_CONFIG="$OUT_CONFIG" \
    PLAT_CONFIG="$PLAT_CONFIG" \
    FEATURES="$FEATURES" \
    "$TARGET"
