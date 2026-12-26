#!/usr/bin/env bash
#
# 双架构一致性检查 —— "让双架构可持续"的单一入口。
#
# 三层检查，从快到慢：
#
#   1. **静态**（毫秒级）：调试残留、能力 cfg 是否又按架构名硬编码、
#      架构层的关键定义是否只有一份。
#   2. **构建**（分钟级）：两个架构各编一遍。`src/arch_contract.rs` 里的
#      契约 trait 会在这里把"某个架构漏实现 / 改了签名"变成编译错误。
#   3. **实跑**（`--run`）：在每个架构的 QEMU 临时写层中运行 basic，
#      核对 glibc 和 musl 原版各 32 项以及来宾清场。
#
# 用法：
#   compat/tools/check-dual-arch.sh              # 静态 + 构建
#   compat/tools/check-dual-arch.sh --run        # 再加两个架构的 QEMU 实跑
#   compat/tools/check-dual-arch.sh --run --arch loongarch64
#   compat/tools/check-dual-arch.sh --static-only
#
# 用 FS_IMG_RV、FS_IMG_LA 指定实际测试盘。可用 QEMU_BIN_RV、QEMU_BIN_LA
# 指定模拟器，QEMU_DATA 指定其固件目录。各次运行证据另存到临时目录。
# 退出码：0 = 全绿；1 = 有检查失败（可直接用于 pre-commit / CI）。

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SRC="$ROOT/compat/oscomp-runner/src"
BASELINE="$ROOT/compat/tools/arch-baseline.tsv"

RUN=0
BUILD=1
TIMEOUT_SEC="${TIMEOUT:-1800}"
ARCHES=(riscv64 loongarch64)

while [[ $# -gt 0 ]]; do
    case "$1" in
        --run) RUN=1 ;;
        --no-build) BUILD=0 ;;
        --static-only) BUILD=0; RUN=0 ;;
        --arch)
            shift
            case "${1:-}" in
                riscv64|loongarch64) ARCHES=("$1") ;;
                *) echo "--arch expects riscv64|loongarch64" >&2; exit 2 ;;
            esac
            ;;
        --timeout) shift; TIMEOUT_SEC="${1:-1800}" ;;
        -h|--help) sed -n '3,20p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
    shift
done

FAILURES=0
fail() { printf '  [FAIL] %s\n' "$*"; FAILURES=$((FAILURES + 1)); }
ok()   { printf '  [ ok ] %s\n' "$*"; }
info() { printf '  [info] %s\n' "$*"; }
head2() { printf '\n=== %s ===\n' "$*"; }

# ---------------------------------------------------------------- 1. 静态检查
#
# 这些规则每一条都对应一次真实踩过的坑，不是风格洁癖。

check_no_debug_leftovers() {
    local pattern='TEMP-DBG|DEBUG-PROBE|dbg!\(|todo!\(|unimplemented!\('
    local hits
    hits="$(grep -rnE "$pattern" "$SRC" 2>/dev/null || true)"
    if [[ -n "$hits" ]]; then
        fail "源码里还有调试残留 / 未实现占位（合并前必须清掉）"
        printf '%s\n' "$hits" | sed 's/^/         /'
    else
        ok "没有 TEMP-DBG / dbg! / todo! / unimplemented! 残留"
    fi
}

check_capability_cfgs() {
    # 能力判断只能走 build.rs 发出的 cfg（has_user_trap / has_external_irq）。
    # 一旦又写成 `any(target_arch = "riscv64", target_arch = "loongarch64")`，
    # 新增架构时必然漏掉 —— `fork()` 的 `trap_return()` 就是这么被挡死的。
    #
    # 极少数地方确实需要"身份"而不是"能力"（如 `uname.machine`）。那类代码
    # 必须在同一行带 `arch-identity-ok` 注释放行，避免这条规则被无声绕过。
    local hits
    hits="$(grep -rn 'any(target_arch = "riscv64", target_arch = "loongarch64")' "$SRC" 2>/dev/null \
            | grep -v 'arch-identity-ok' || true)"
    if [[ -n "$hits" ]]; then
        fail "能力判断又在枚举架构名，请改用 build.rs 的 has_user_trap / has_external_irq"
        printf '%s\n' "$hits" | sed 's/^/         /'
    else
        ok "能力 cfg 只用 has_user_trap / has_external_irq"
    fi
}

check_single_source_trampoline() {
    # sigreturn 跳板机器码必须只有一份定义：以前三处调用点各抄一份，
    # 其中 `execve` 那份写死了 RISC-V 字节（龙芯上 SIGILL）。
    local riscv la
    riscv="$(grep -rno '0x93, 0x08, 0xb0, 0x08' "$SRC" 2>/dev/null | wc -l)"
    la="$(grep -rno '^oscomp_la64_sigreturn:$' "$SRC" 2>/dev/null | wc -l)"
    if [[ "$riscv" -eq 1 && "$la" -eq 1 ]]; then
        ok "sigreturn 跳板在每个架构里只有一份定义"
    else
        fail "sigreturn 跳板定义计数有误（riscv=$riscv, la=$la，应各为 1）"
        grep -rn '0x93, 0x08, 0xb0, 0x08\|^oscomp_la64_sigreturn:$' "$SRC" | sed 's/^/         /'
    fi
}

check_arch_modules() {
    local f
    for f in "$ROOT/compat/oscomp-runner/build.rs" \
             "$SRC/arch_contract.rs" \
             "$SRC/trap/mod.rs" \
             "$SRC/trap_la64/mod.rs" \
             "$SRC/trap_stub.rs"; do
        [[ -f "$f" ]] || fail "缺少架构层文件：${f#"$ROOT"/}"
    done
    for f in "$SRC/trap/mod.rs" "$SRC/trap_la64/mod.rs" "$SRC/trap_stub.rs"; do
        grep -q 'fn sigreturn_trampoline' "$f" \
            || fail "${f#"$ROOT"/} 没有 sigreturn_trampoline()"
    done
    ok "架构层文件齐全（build.rs / arch_contract / trap / trap_la64 / trap_stub）"
}

run_static_checks() {
    head2 "1/3 静态检查"
    check_no_debug_leftovers
    check_capability_cfgs
    check_single_source_trampoline
    check_arch_modules
}


# ---------------------------------------------------------------- 2. 构建
#
# 编译期契约（arch_contract.rs）在这里起作用：任何一个架构的 trap 模块
# 少一个函数或签名对不上，`make kernel-<arch>` 直接失败。

build_arch() {
    local arch="$1" target log
    local -a build=(make -C "$ROOT")
    target="kernel-$(arch_prefix "$arch")"
    if [[ "$RUN" -eq 1 ]]; then
        build=(env ALVENX_TEST_ABI=both ALVENX_TEST_SUITES=basic RUNNER_ONLY= "${build[@]}")
    fi
    log="/tmp/check-dual-build-$arch.log"
    printf '  [....] 构建 %s（日志：%s）\n' "$arch" "$log"
    if "${build[@]}" "$target" >"$log" 2>&1; then
        ok "构建 $arch"
    else
        fail "构建 $arch 失败，日志末尾："
        tail -n 40 "$log" | sed 's/^/         /'
    fi
}

run_builds() {
    head2 "2/3 构建"
    local arch
    for arch in "${ARCHES[@]}"; do
        build_arch "$arch"
    done
}

# ---------------------------------------------------------------- 3. 实跑
#
arch_prefix() {
    case "$1" in
        riscv64) echo rv ;;
        loongarch64) echo la ;;
    esac
}

find_fs_img() {
    local prefix="$1" name dir override
    if [[ "$prefix" == rv ]]; then
        override="${FS_IMG_RV:-}"
    else
        override="${FS_IMG_LA:-}"
    fi
    if [[ -z "$override" && "${#ARCHES[@]}" -eq 1 ]]; then
        override="${FS_IMG:-}"
    fi
    if [[ -n "$override" ]]; then
        [[ -f "$override" && -s "$override" && -r "$override" ]] && realpath -e -- "$override"
        return
    fi
    name="sdcard-$prefix.img"
    for dir in "$ROOT" "$ROOT/testsuits-for-oskernel"; do
        if [[ -f "$dir/$name" && -s "$dir/$name" && -r "$dir/$name" ]]; then
            realpath -e -- "$dir/$name"
            return
        fi
    done
    return 1
}

check_basic_receipt() {
    python3 - "$ROOT/compat/tools/rv64-suite-report.py" "$BASELINE" "$1" <<'PY_VERIFY'
import json
from pathlib import Path
import runpy
import sys


def require(condition, message):
    if not condition:
        raise SystemExit(message)


reporter, baseline, output = map(Path, sys.argv[1:])
names = [
    line.strip() for line in baseline.read_text().splitlines()
    if line.strip() and not line.lstrip().startswith("#")
]
expected = set(names)
require(len(names) == len(expected) == 32, "basic 清单必须包含 32 个不同的原版用例")
build_report = runpy.run_path(str(reporter))["build_report"]

previous_end = 0
for libc in ("glibc", "musl"):
    group_name = f"basic-{libc}"
    try:
        report = build_report(libc, [output], multi_abi=True)
    except (OSError, TypeError, ValueError) as error:
        raise SystemExit(f"{group_name}: {error}")

    (output / f"{libc}.json").write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n")
    run, = report["runs"]
    require(run["host_exit"] == 0, f"{group_name}: 宿主退出值 {run['host_exit']}")
    require(run["selection"]["suites"] == ["basic"], f"{group_name}: 实际构建未限定 basic")
    require(run["runner_stop"] is None, f"{group_name}: 来宾运行器提前停止")
    require(not run["input_changes"], f"{group_name}: 运行期间输入文件改变")
    group = report["groups"][group_name]
    require(len(group["start"]) == len(group["end"]) == 1,
            f"{group_name}: 缺少唯一组起止标记")
    start, end = group["start"][0]["line"], group["end"][0]["line"]
    require(previous_end < start < end, f"{group_name}: 组起止次序错误")
    previous_end = end

    cases = group["cases"]
    require(cases.keys() == expected,
            f"{group_name}: 缺少 {sorted(expected - cases.keys())}，多出 {sorted(cases.keys() - expected)}")
    cleanup = group["cleanup"]
    require(len(cleanup) == 32 and {row.get("case") for row in cleanup} == expected
            and all(row["remaining"] == 0 for row in cleanup),
            f"{group_name}: 需要 32 条逐例零残留记录")
    cleanups = {row["case"]: row["line"] for row in cleanup}
    for name in names:
        case = cases[name]
        results = case["result_history"]
        require(len(case["planned"]) == len(case["started"]) == len(results) == 1
                and case["status"] == "pass" and case["exit_code"] == 0,
                f"{group_name}/{name}: 需要唯一实跑回执且退出 0，实际 {case['status']} / {case['exit_code']}")
        require(start < case["planned"][0]["line"] < case["started"][0]["line"]
                < cleanups[name] < results[0]["line"] < end,
                f"{group_name}/{name}: 计划、执行、清场、结果和组结束的次序错误")
    print(f"{group_name}: 32/32，逐例零残留")

completed, sweep = run["runner_completed"], run["final_sweep"]
require(run["only_init"] and completed and previous_end < completed["line"] < sweep["line"],
        "两组结束后须有运行器完成标记，终场只剩 init")
PY_VERIFY
}

run_arch() {
    local arch="$1" prefix kernel img aux qemu_bin qemu_version out rc verdict
    prefix="$(arch_prefix "$arch")"
    kernel="$ROOT/kernel-$prefix"
    if ! img="$(find_fs_img "$prefix")"; then
        fail "$arch：需要原版测试盘及挂载测试使用的 FAT 分区，参见 FS_IMG_RV / FS_IMG_LA"
        return
    fi

    if [[ "$prefix" == rv ]]; then
        aux="${AUX_IMG:-$ROOT/disk.img}"
        qemu_bin="${QEMU_BIN_RV:-qemu-system-riscv64}"
    else
        aux="${AUX_IMG:-$ROOT/disk-la-extra.img}"
        qemu_bin="${QEMU_BIN_LA:-qemu-system-loongarch64}"
    fi
    if ! qemu_version="$("$qemu_bin" --version)"; then
        fail "$arch：无法运行模拟器 $qemu_bin"
        return
    fi
    if ! out="$(mktemp -d "${TMPDIR:-/tmp}/check-dual-$arch.XXXXXXXX")"; then
        fail "$arch：无法创建运行证据目录"
        return
    fi
    local -a inputs=("$kernel" "$img")
    [[ -f "$aux" ]] && inputs+=("$aux")
    printf 'arch=%s\nkernel=%s\nrun_disk=%s\n' "$arch" "$kernel" "$img" >"$out/context.txt"
    printf 'worktree_head=%s\nqemu=%s\nqemu_bin=%s\nqemu_data=%s\n' \
        "$(git -C "$ROOT" rev-parse HEAD)" "${qemu_version%%$'\n'*}" "$qemu_bin" "${QEMU_DATA:-}" >>"$out/context.txt"
    if ! sha256sum -- "${inputs[@]}" >"$out/input.sha256"; then
        fail "$arch：无法记录内核和测试盘散列"
        return
    fi

    printf '  [....] 运行 %s（镜像 %s，超时 %ss，证据 %s）\n' \
        "$arch" "$img" "$TIMEOUT_SEC" "$out"
    rc=0
    MEM=1G SMP=1 FS_IMG="$img" AUX_IMG="$aux" QEMU_BIN="$qemu_bin" QEMU_SNAPSHOT=1 \
        timeout --kill-after=10s "${TIMEOUT_SEC}s" "$ROOT/compat/tools/run-system-qemu.sh" "$arch" \
        </dev/null >"$out/serial.log" 2>&1 || rc=$?
    printf '%s\n' "$rc" >"$out/host-status.txt"
    if ! sha256sum -- "${inputs[@]}" >"$out/output.sha256" \
        || ! cmp -s "$out/input.sha256" "$out/output.sha256"; then
        fail "$arch：输入文件散列未保持一致，见 $out"
        return
    fi
    if [[ "$rc" -ne 0 ]]; then
        fail "$arch：宿主退出 $rc，见 $out/serial.log"
        tail -n 15 "$out/serial.log" | sed 's/^/         /'
        return
    fi
    if verdict="$(check_basic_receipt "$out" 2>&1)"; then
        ok "$arch：双目录 basic 64/64，终场仅 init"
    else
        fail "$arch：basic 验收失败，见 $out"
        printf '%s\n' "$verdict" | sed 's/^/         /'
    fi
}

run_archs() {
    head2 "3/3 实跑（QEMU）"
    local arch
    for arch in "${ARCHES[@]}"; do
        run_arch "$arch"
    done
}

# ---------------------------------------------------------------- main

printf '双架构检查：arch=%s 构建=%s 实跑=%s\n' "${ARCHES[*]}" "$BUILD" "$RUN"

run_static_checks
[[ "$BUILD" -eq 1 ]] && run_builds
[[ "$RUN" -eq 1 && "$FAILURES" -eq 0 ]] && run_archs

printf '\n'
if [[ "$FAILURES" -eq 0 ]]; then
    printf '全部检查通过。\n'
    exit 0
fi
printf '有 %d 项检查失败。\n' "$FAILURES"
exit 1
