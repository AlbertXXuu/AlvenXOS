#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
ARCH="${1:-riscv64}"
# Must match `phys-memory-size` in platconfig/<arch>-qemu-virt.toml (1G for
# riscv64, see Makefile). The page allocator trusts the compile-time RAM size,
# so a smaller `-m` would hand out pages past the end of real RAM and the
# kernel would take a store access fault while zeroing them.
MEM="${MEM:-1G}"
SMP="${SMP:-1}"

case "$ARCH" in
    riscv64)
        kernel="$ROOT/kernel-rv"
        fs_img="${FS_IMG:-$ROOT/sdcard-rv.img}"
        aux_img="${AUX_IMG:-$ROOT/disk.img}"
        exec_cmd=(
            qemu-system-riscv64
            -machine virt
            -kernel "$kernel"
            -m "$MEM"
            -nographic
            -smp "$SMP"
            -bios default
            -drive "file=$fs_img,if=none,format=raw,id=x0"
            -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0
            -no-reboot
            -device virtio-net-device,netdev=net
            -netdev user,id=net
            -rtc base=utc
        )
        if [[ -f "$aux_img" ]]; then
            exec_cmd+=(
                -drive "file=$aux_img,if=none,format=raw,id=x1"
                -device virtio-blk-device,drive=x1,bus=virtio-mmio-bus.1
            )
        fi
        ;;
    loongarch64)
        kernel="$ROOT/kernel-la"
        fs_img="${FS_IMG:-$ROOT/sdcard-la.img}"
        aux_img="${AUX_IMG:-$ROOT/disk-la-extra.img}"
        # LoongArch `virt` exposes virtio over PCI, not virtio-mmio. Do not
        # attach these devices to `virtio-mmio-bus.N`: that bus only exists on
        # the MMIO transport and QEMU would abort with
        # "Bus 'virtio-mmio-bus.0' not found". Let QEMU auto-assign PCI slots.
        exec_cmd=(
            qemu-system-loongarch64
            -machine virt
            -kernel "$kernel"
            -m "$MEM"
            -nographic
            -smp "$SMP"
            -drive "file=$fs_img,if=none,format=raw,id=x0"
            -device virtio-blk-pci,drive=x0
            -no-reboot
            -device virtio-net-pci,netdev=net0
            -netdev user,id=net0,hostfwd=tcp::5555-:5555,hostfwd=udp::5555-:5555
            -rtc base=utc
        )
        if [[ -f "$aux_img" ]]; then
            exec_cmd+=(
                -drive "file=$aux_img,if=none,format=raw,id=x1"
                -device virtio-blk-pci,drive=x1
            )
        fi
        ;;
    *)
        echo "unsupported arch: $ARCH" >&2
        exit 1
        ;;
esac

if [[ ! -f "$kernel" ]]; then
    echo "kernel image is missing: $kernel" >&2
    exit 1
fi

if [[ ! -f "$fs_img" ]]; then
    echo "testsuite ext4 image is missing: $fs_img" >&2
    exit 1
fi

if [[ -n "${QEMU_BIN:-}" ]]; then
    exec_cmd[0]="$QEMU_BIN"
fi
if [[ -n "${QEMU_DATA:-}" ]]; then
    exec_cmd+=(-L "$QEMU_DATA")
fi
if [[ "${QEMU_SNAPSHOT:-0}" == 1 ]]; then
    exec_cmd+=(-snapshot)
fi

printf 'running system qemu:'
printf ' %q' "${exec_cmd[@]}"
printf '\n'
exec "${exec_cmd[@]}"
