#!/usr/bin/env bash
# Start from a fresh export. No branch switches, image mounts or writes to the checkout.
set -euo pipefail
base=$(cd -- "$(dirname -- "$0")" && pwd)
repo=$(git -C "$base" rev-parse --show-toplevel)
for name in FS_IMG_RV FS_IMG_LA QEMU_DATA; do
  [[ ${!name:-} == /* ]] || { echo "Expected absolute path for $name" >&2; exit 2; }
done
export FS_IMG_LA FS_IMG_RV QEMU_DATA
export QEMU_BIN_RV=$(command -v qemu-system-riscv64)
export QEMU_BIN_LA=$(command -v qemu-system-loongarch64)
test -x "$QEMU_BIN_RV"; test -x "$QEMU_BIN_LA"; test -d "$QEMU_DATA"
export CARGO_NET_OFFLINE=true RUSTUP_TOOLCHAIN=nightly-2025-05-20 CARGO_BUILD_JOBS=10
export RISCV64_CROSS_COMPILE=riscv64-linux-gnu-
RV64_GLIBC_LIBGCC=$(riscv64-linux-gnu-gcc -print-file-name=libgcc_s.so.1)
test -f "$RV64_GLIBC_LIBGCC"; export RV64_GLIBC_LIBGCC
unset ALVENX_TEST_ABI ALVENX_TEST_SUITES ALVENX_LTP_CASES ALVENX_TEST_TRACE ALVENX_TEST_IO
unset BUS LOG MODE SMP APP_FEATURES APP_DEFAULT_FEATURES AUX_IMG RUNNER_ONLY
cd "$(mktemp -d)"
printf 'Evidence directory %s\n' "$PWD"
mkdir runs defaults source
revision=8c7db1957dd056c141322cb84e442fb6de1c8753
git -C "$repo" rev-parse "$revision" "$revision^{tree}" >source.txt
test "$(tail -1 source.txt)" = 6b787fee8fbd446117d23feabab045bd870028bc
git -C "$repo" archive "$revision" | tar xf - -C source
rc=0
(cd source && timeout -k 10s 420s make -j2 all) >defaults/build.log 2>&1 || rc=$?
echo "$rc" >defaults/exit; test "$rc" = 0
cp source/kernel-rv source/kernel-la defaults/
sha256sum defaults/kernel-* "$QEMU_BIN_RV" "$QEMU_BIN_LA" "$RV64_GLIBC_LIBGCC" >defaults/kernel-and-tools.sha256
export ALVENX_TEST_ABI=both ALVENX_TEST_SUITES=basic,ltp,netperf
export ALVENX_LTP_CASES='fork01:60,waitid10:60,clock_nanosleep04:90,setitimer01:180,nanosleep01:180'
unset BUS LOG MODE SMP APP_FEATURES APP_DEFAULT_FEATURES AUX_IMG RUNNER_ONLY ALVENX_TEST_TRACE ALVENX_TEST_IO
rev=8c7db1957dd056c141322cb84e442fb6de1c8753
tree=6b787fee8fbd446117d23feabab045bd870028bc
test "$(head -1 source.txt)" = "$rev"
test "$(tail -1 source.txt)" = "$tree"
test "$(cat defaults/exit)" = 0
exec 9>run.lock;flock -w 60 9
for arch in rv la; do
  out="$PWD/runs/$arch"
  mkdir "$out"
  if [[ "$arch" = rv ]]; then
    label=riscv64
    target=riscv64gc-unknown-none-elf
    expected=d6cc78e723533edacdf09e3133bebdd97e0c763c00bd57547daa0b8b4549a7ed
    q="$QEMU_BIN_RV"; img="$FS_IMG_RV"
    bus=(-bios default -drive "file=$img,if=none,format=raw,id=x0" -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 -no-reboot -device virtio-net-device,netdev=net -netdev user,id=net,restrict=on)
  else
    label=loongarch64
    target=loongarch64-unknown-none-softfloat
    expected=9b6ad5b4faa5f19313fac5d029f1ba6289252206568068e62d5b1c1cd6c2bbf7
    q="$QEMU_BIN_LA"; img="$FS_IMG_LA"
    bus=(-drive "file=$img,if=none,format=raw,id=x0" -device virtio-blk-pci,drive=x0 -no-reboot -device virtio-net-pci,netdev=net0 -netdev user,id=net0,restrict=on)
  fi
  date -Iseconds >"$out/build-start"
  rc=0
  timeout -k 10s 300s make -C source -j2 "kernel-$arch" >"$out/build.log" 2>&1 || rc=$?
  echo "$rc" >"$out/build.exit"; test "$rc" = 0
  grep -h '^# env-dep:ALVENX_' "source/target/$target/release/deps"/oscomp_runner-*.d >"$out/compiled-env.txt"
  for var in ALVENX_TEST_ABI ALVENX_TEST_SUITES ALVENX_LTP_CASES; do
    grep -Fxq "# env-dep:$var=${!var}" "$out/compiled-env.txt"
  done
  test "$("$q" --version | sed -n '1p')" = "QEMU emulator version 10.0.2"
  k="$out/kernel-$arch"; cp "source/kernel-$arch" "$k"
  sha256sum "$k" "$img" >"$out/input.sha256"
  test "$(tail -1 "$out/input.sha256"|cut -d' ' -f1)" = "$expected"
  args=("$q" -L "$QEMU_DATA" -machine virt -kernel "$k" -m 1G -display none -monitor none -serial "file:$out/serial.log" -smp 1 "${bus[@]}" -rtc base=utc -snapshot)
  printf '%q ' "${args[@]}" >"$out/qemu-effective-argv.txt"
  printf 'source=%s\ntree=%s\narch=%s\nqemu=%s\nhost_timeout_seconds=330\nstarted_utc=%s\n' "$rev" "$tree" "$label" "$("$q" --version | sed -n '1p')" "$(date -u +%FT%TZ)" >"$out/context.txt"
  printf 'kernel=%s\nrun_disk=%s\n' "$k" "$img" >>"$out/context.txt"
  timeout -k 10s 330s "${args[@]}" </dev/null >"$out/host.log" 2>&1 || rc=$?
  echo "$rc" >"$out/host-status.txt"
  echo "finished_utc=$(date -u +%FT%TZ)" >>"$out/context.txt"
  sha256sum "$k" "$img" >"$out/output.sha256"
  cmp "$out/input.sha256" "$out/output.sha256"
  for abi in glibc musl; do
    rc2=0
    python3 -B source/compat/tools/rv64-suite-report.py --multi-abi --libc "$abi" "$out" >"$out/$abi.json" 2>"$out/$abi.stderr" || rc2=$?
    echo "$rc2" >"$out/$abi.report.exit"
    test "$rc2" = 0
  done
  echo "$arch host=$rc"
  tail -7 "$out/serial.log"
done
python3 -B "$base/verify.py" --runs "$PWD/runs"
