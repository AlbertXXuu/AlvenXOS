#!/usr/bin/env bash
# Select the guest's glibc unwinder from the RISC-V cross toolchain.
set -euo pipefail
export LC_ALL=C
output=$1
library=${RV64_GLIBC_LIBGCC:-}
if [[ -z $library ]]; then
    compiler=${RISCV64_CROSS_COMPILE:-riscv64-linux-gnu-}gcc
    if [[ $compiler != *-gnu-gcc ]] || ! command -v "$compiler" >/dev/null; then
        compiler=riscv64-linux-gnu-gcc
    fi
    if command -v "$compiler" >/dev/null; then
        library=$("$compiler" -print-file-name=libgcc_s.so.1)
    fi
    if [[ ! -f $library ]]; then
        echo 'cargo:warning=No RV64 GNU libgcc_s present; guest glibc unwinding requires a system copy or RV64_GLIBC_LIBGCC'
        exit 0
    fi
fi
library=$(realpath -e "$library")
header=$(readelf -hW "$library")
dynamic=$(readelf -dW "$library")
if ! grep -Eq 'Class: +ELF64' <<<"$header" || ! grep -Eq 'Data:.*little endian' <<<"$header" ||
   ! grep -Eq 'Machine: +RISC-V' <<<"$header" || ! grep -Eq 'Flags:.*double-float ABI' <<<"$header" ||
   ! grep -Fq 'Library soname: [libgcc_s.so.1]' <<<"$dynamic" ||
   ! grep -Fq 'Shared library: [libc.so.6]' <<<"$dynamic"; then
    echo "Expected an ELF64 little-endian RISC-V LP64D glibc libgcc_s.so.1: $library" >&2
    exit 1
fi
cp "$library" "$output/libgcc_s.so.1"
echo "cargo:rerun-if-changed=$library"
echo 'cargo:rustc-cfg=rv64_glibc_unwinder'
