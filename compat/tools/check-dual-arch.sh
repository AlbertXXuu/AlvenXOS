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
#   3. **实跑**（`--run`，十分钟级）：两个架构各跑一次 QEMU，用
#      `arch-baseline.tsv` 里的 PASS/FAIL 基线比对。
#
# 用法：
#   compat/tools/check-dual-arch.sh              # 静态 + 构建
#   compat/tools/check-dual-arch.sh --run        # 再加两个架构的 QEMU 实跑
#   compat/tools/check-dual-arch.sh --run --arch loongarch64
#   compat/tools/check-dual-arch.sh --static-only
#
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
    target="kernel-$([[ "$arch" == riscv64 ]] && echo rv || echo la)"
    log="/tmp/check-dual-build-$arch.log"
    printf '  [....] 构建 %s（日志：%s）\n' "$arch" "$log"
    if make -C "$ROOT" "$target" >"$log" 2>&1; then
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
# 只有两个约束：必须跑到 "All test suites completed!"（说明整套跑到了结尾，
# 而不是中途 panic / 卡死），并且 PASS/FAIL 数不低于基线。

arch_prefix() {
    case "$1" in
        riscv64) echo rv ;;
        loongarch64) echo la ;;
    esac
}

find_fs_img() {
    local name dir
    name="sdcard-$(arch_prefix "$1").img"
    for dir in "$ROOT" "$ROOT/testsuits-for-oskernel"; do
        if [[ -f "$dir/$name" ]]; then
            printf '%s\n' "$dir/$name"
            return 0
        fi
    done
    return 1
}

baseline_for() {
    # 输出 "<min_pass> <max_fail>"；没有基线则输出空。
    [[ -f "$BASELINE" ]] || return 0
    awk -v a="$1" '$1 == a && $0 !~ /^#/ { print $2, $3 }' "$BASELINE"
}

run_arch() {
    local arch="$1" prefix log img baseline min_pass max_fail pass fail_count rc
    prefix="$(arch_prefix "$arch")"
    log="/tmp/check-dual-run-$arch.log"

    if ! img="$(find_fs_img "$arch")"; then
        fail "$arch：找不到 sdcard-$prefix.img（先 make disk-$prefix）"
        return
    fi

    printf '  [....] 运行 %s（镜像 %s，超时 %ss，日志 %s）\n' \
        "$arch" "${img#"$ROOT"/}" "$TIMEOUT_SEC" "$log"
    FS_IMG="$img" timeout "$TIMEOUT_SEC" \
        "$ROOT/compat/tools/run-system-qemu.sh" "$arch" >"$log" 2>&1
    rc=$?
    # 124 = 被 timeout 掐掉（卡死）；QEMU 自己正常关机时 rc=0。
    if [[ "$rc" -eq 124 ]]; then
        fail "$arch：跑超时（${TIMEOUT_SEC}s），最后 15 行："
        tail -n 15 "$log" | sed 's/^/         /'
        return
    fi

    pass="$(grep -c '\[PASS\]' "$log")"
    fail_count="$(grep -c '\[FAIL\]' "$log")"

    if ! grep -q 'All test suites completed!' "$log"; then
        fail "$arch：没有跑到 \"All test suites completed!\"（qemu rc=$rc），最后 15 行："
        tail -n 15 "$log" | sed 's/^/         /'
        return
    fi

    baseline="$(baseline_for "$arch")"
    if [[ -z "$baseline" ]]; then
        info "$arch 实跑完成：PASS=$pass FAIL=$fail_count（没有基线，未判定）"
        info "确认这轮结果可接受后，把它写进 ${BASELINE#"$ROOT"/}"
        return
    fi
    read -r min_pass max_fail <<<"$baseline"
    if [[ "$pass" -ge "$min_pass" && "$fail_count" -le "$max_fail" ]]; then
        ok "$arch：PASS=$pass (>= $min_pass)，FAIL=$fail_count (<= $max_fail)"
    else
        fail "$arch：回归！PASS=$pass（基线 >= $min_pass），FAIL=$fail_count（基线 <= $max_fail）"
        info "失败用例（供比对）："
        grep '\[FAIL\]' "$log" | head -n 40 | sed 's/^/         /'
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
[[ "$RUN" -eq 1 ]] && run_archs

printf '\n'
if [[ "$FAILURES" -eq 0 ]]; then
    printf '全部检查通过。\n'
    exit 0
fi
printf '有 %d 项检查失败。\n' "$FAILURES"
exit 1
