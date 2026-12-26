#!/usr/bin/env bash
# Build the guest's musl interpreter from the vendored upstream release.
set -euo pipefail
vendor=$(cd "$(dirname "$0")" && pwd)
work=$1
prefix=${RISCV64_CROSS_COMPILE:-riscv64-linux-gnu-}
if [[ -z ${RISCV64_CROSS_COMPILE:-} ]] && ! command -v "${prefix}gcc" >/dev/null; then
    prefix=riscv64-linux-musl-
fi
command -v "${prefix}gcc" >/dev/null || {
    echo "Install a RISC-V Linux cross GCC or set RISCV64_CROSS_COMPILE" >&2
    exit 1
}
sha256sum --check --status <<<"a9a118bbe84d8764da0ea0d28b3ab3fae8477fc7e4085d90102b8596fc7c75e4  $vendor/musl-1.2.5.tar.gz"
mkdir -p "$work"
# A changed compiler prefix or build script must not reuse prior objects.
build=$(mktemp -d "$work/musl-build.XXXXXX")
trap 'rm -rf -- "$build"' EXIT
tar -xzf "$vendor/musl-1.2.5.tar.gz" -C "$build"
cd "$build/musl-1.2.5"
GIT_CEILING_DIRECTORIES="$build" git apply "$vendor/scheduler-abi.patch"
CC="${prefix}gcc" CROSS_COMPILE="$prefix" CFLAGS="-Os -march=rv64gc -mabi=lp64d" \
    ./configure --target=riscv64-linux-musl --disable-static --disable-wrapper
make -j"${NUM_JOBS:-1}" lib/libc.so
"${prefix}objcopy" --strip-unneeded --add-section .musl-copyright=COPYRIGHT \
    lib/libc.so "$build/ld-musl-riscv64.so.1"
mv "$build/ld-musl-riscv64.so.1" "$work/ld-musl-riscv64.so.1"
