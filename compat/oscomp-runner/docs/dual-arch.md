# 双架构（RISC-V64 + LoongArch64）可持续性指南

这份文档解决一个问题：**怎么让"同一份内核跑在两个架构上"长期不被写歪**。

LoongArch64 移植过程中修掉 4 个架构 bug 之后，真正剩下的风险不是"某个指令写错"，
而是**两个架构的实现悄悄分叉**：一处漏改，症状出现在很远的地方，下一次调试又要
从头再来一遍。本文记录分层的边界、编译期就能抓住的东西、以及每个架构必须遵守
的不变量。

> 一句话上手：改完架构相关代码跑 `make check-dual`（详见第 8 节）。

---

## 1. 三层结构

```
┌──────────────────────────────────────────────────────────────────────┐
│ 架构无关层（绝大多数代码，不应出现任何 target_arch）                 │
│   process.rs  syscall.rs  task.rs  test_elf_runner.rs  memfs/myfs     │
│   cred.rs  procfs.rs  net.rs  uaccess.rs  elf_loader.rs  drivers/     │
└──────────────────────────────────────────────────────────────────────┘
        │ 只依赖两样东西：
        │   (a) `crate::trap::*` 这一组 API（第 3 节，编译期契约）
        │   (b) `has_user_trap` / `has_external_irq` 能力 cfg（第 2 节）
┌──────────────────────────────────────────────────────────────────────┐
│ 架构层（只在这里出现 target_arch）                                   │
│   RISC-V : trap/{mod,context,trap}.rs   timer.rs  sbi.rs  plic.rs    │
│            irq.rs  board/                                           │
│   LoongArch: trap_la64/{mod,context,trap.S}  timer.rs                │
│   其它架构: trap_stub.rs（空实现，运行期显式 panic）                 │
└──────────────────────────────────────────────────────────────────────┘
```

关键点：**架构无关层不认识任何架构名**。它需要"能不能进用户态"就问
`has_user_trap`，需要"能不能收串口中断"就问 `has_external_irq`。

---

## 2. 能力 cfg（`build.rs`）

`compat/oscomp-runner/build.rs` 按 `CARGO_CFG_TARGET_ARCH` 发出两个能力 cfg：

| cfg | 含义 | riscv64 | loongarch64 |
|-----|------|:-------:|:-----------:|
| `has_user_trap` | 有完整的用户态陷入/返回（`trap_handler` + `trap_return` + `TrapContext`） | ✅ | ✅ |
| `has_external_irq` | 有外部中断控制器且能收串口接收中断（PLIC + UART0 RX） | ✅ | ❌ |

规则：

* **能力** → 用上面两个 cfg。典型位置：`fork`/`clone` 子任务入口的
  `trap_return()`、`read(0, ..)` 的串口输入分支、`/proc/interrupts` 的计数、
  `mod timer;` 是否挂载。
* **身份** → 留在原地的 `#[cfg(target_arch = "riscv64")]`，只出现在架构层内部
  （`satp` 编码、`sstatus`/`PRMD`、`sret`/`ertn`、SBI、PLIC）。
  唯一"身份出现在上层"的例子是 `uname` 的 `machine` 字段（`syscall.rs`），
  那里给 `has_user_trap` 兜底 `"unknown\0"`。

为什么要有这层间接：以前 `any(target_arch = "riscv64", target_arch = "loongarch64")`
这种写法散落在 5 个文件共 13 处，加架构/改判断时必漏。真实代价是 `fork()` 里
子进程入口的 `crate::trap::trap_return()` 曾被 `#[cfg(target_arch = "riscv64")]`
挡住，龙芯上 fork 出来的子进程直接走 fallback 退出——`fork` 系列用例全挂，
日志里只有一行 "not implemented"。

`compat/tools/check-dual-arch.sh` 会把"又用架构名枚举能力"当成错误拦下来
（确属身份的少量代码需在同一行标 `arch-identity-ok`）。

---

## 3. 编译期契约（`src/arch_contract.rs`）

`arch_contract.rs` 定义 `trait UserTrapArch`，并给当前架构写一个**只做转发**的
`impl`。它的唯一作用是让"漏实现 / 签名漂移"变成编译错误：

```rust
// 任何一个方法对不上，这里就编不过，而不是等某个用例在龙芯上跑出诡异结果
impl UserTrapArch for Active {
    fn trap_return() -> ! { crate::trap::trap_return() }
    fn sigreturn_trampoline() -> [u8; 8] { crate::trap::sigreturn_trampoline() }
    // ...
}
```

契约要求每个 `has_user_trap` 架构提供：

| 项 | 用途 |
|----|------|
| `init()` | 装陷入入口（`stvec` / `EENTRY`）+ 架构私有准备（龙芯上打开 `EUEN.FPE`） |
| `enable_timer_interrupt()` | 使能时钟中断线 |
| `map_trampoline()` / `map_trampoline_to_user(&mut AddrSpace)` | 陷入入口镜像到内核/用户地址空间 |
| `sigreturn_trampoline() -> [u8; 8]` | 信号返回跳板字节码（**架构唯一来源**） |
| `trap_handler() -> !` / `trap_return() -> !` | 陷入主函数 / 返回用户态 |
| `TrapContext::zeroed()` / `set_sp()` / `app_init_context()` | 陷阱上下文构造（`execve`/`fork`/`clone` 都用） |

同一文件里还有一组 `const _: () = assert!(..)`：

* `size_of::<TrapContext>() == 72 * 8`、`align_of == 8`
  —— 这是 Rust 与 `trap.S` 之间的 ABI（见第 4 节）；
* `has_external_irq` 蕴含 `has_user_trap`。

新增架构时**只要这个 impl 能编译**，说明架构层对着上层的接口是齐的；
剩下的只是"这个架构自己怎么实现"。

---

## 4. 不变量：72 槽陷阱上下文

`TrapContext` 是两个架构共用的一条 ABI，架构无关的代码把它当**不透明的 72 槽
记录**（每槽 8 字节）使用，只碰 `x[..]`、`sepc` 和几个记账字段：

```
槽 0..31    x[0..32]      整数寄存器（槽号沿用 RISC-V 编号：x[1]=ra, x[2]=sp, x[10..17]=a0..a7）
槽 32       sstatus       RISC-V: sstatus     LoongArch: PRMD
槽 33       sepc          RISC-V: sepc        LoongArch: ERA
槽 34       kernel_satp   RISC-V: 内核 satp   LoongArch: 未用（DMW2 直映）
槽 35       kernel_sp     陷入后切到哪个内核栈顶
槽 36       trap_handler  trap_handler() 地址
槽 37       kernel_tp     内核 tp（用户 TLS 会占用 tp）
槽 38       kernel_gp     RISC-V: gp/per-CPU；LoongArch: $r21
槽 39..70   fp[0..32]     浮点寄存器
槽 71       fcsr          FP 控制状态
```

两个架构的 `trap.S` 都按"槽号 × 8"取址，所以：

* 改字段顺序/增删字段 = 同时改 `trap.S` 的偏移；
* `arch_contract.rs` 的 size/align 断言会把忘改的一边钉死在编译期。

龙芯把 GPR 映射到 RISC-V 槽号（`$ra→x[1]`、`$a0..$a7→x[10..17]`、`$fp→x[22]` …），
完整对照表在 `src/trap_la64/context.rs` 的模块文档里。这样 `cx.x[10]` 就是
"系统调用返回值/第一个参数"，信号、`fork` 返回值等架构无关代码全部不用改。


---

## 5. 每个架构必须遵守的不变量

### 5.1 RISC-V64（`src/trap/`、`timer.rs`、`sbi.rs`、`plic.rs`、`irq.rs`）

| 主题 | 做法 |
|------|------|
| 陷入入口 | `stvec = TRAMPOLINE`，trampoline 页同时映射进内核页表和每个用户页表（`map_trampoline` / `map_trampoline_to_user`）；`sscratch` 与 `sp` 交换，现场存到用户空间那一页陷阱上下文 |
| 内核态陷入 | `sscratch` 指向 `trap_from_kernel`，`__alltraps_k` 在内核栈上建 34 槽帧 |
| 页表切换 | `satp = (8 << 60) \| PPN`；trampoline 里 `csrw satp` + `sfence.vma` |
| 返回用户态 | `sstatus.SPP=U`、`SPIE=1`、`SIE=0`，然后 `sret`（`SIE=0` 是关键：否则 trampoline 里会被定时器打断） |
| 浮点 | `sstatus.FS != Off` 才能执行 `f` 指令，`exec` 时置 `FS=Initial`；`trap.S` 只在 `FS != 0` 时保存/恢复 32 个 f 寄存器 |
| 定时器 | SBI `set_timer`（一次性），每次陷入重新装 |
| 外部中断 | PLIC，目前只注册 UART0（source 10） |

### 5.2 LoongArch64（`src/trap_la64/`、`timer.rs`）

| 主题 | 做法 |
|------|------|
| 陷入入口 | `EENTRY(0xc) = la64_trap_entry`，代码在 DMW2 直映窗口里，**不需要 trampoline**（`map_trampoline` 是空操作，保留只是为了 API 一致） |
| 内核现场 | LoongArch 没有 `sscratch`：用 4 个内核私有 CSR 暂存（`KSAVE_KSP=0x30`、`KSAVE_TEMP=0x31`、`KSAVE_R21=0x32`、`KSAVE_TP=0x33`） |
| 页表切换 | `PGDL(0x19)` 直接写页表根**物理地址**（无 mode 位，低 12 位为 0） |
| 返回用户态 | `ertn`，从 `PRMD(0x1)` 恢复：`PPLV=3`（回 PLV3）+ `PIE=1`（开中断） |
| 浮点 | 必须置 `EUEN(0x2).FPE`（`enable_fpu()`），否则第一条 `f` 指令触发 `INE`；`trap.S` 只在 `EUEN.FPE` 置位时保存/恢复 f 寄存器 |
| 定时器 | `TCFG(0x41)` 周期模式：`(ticks & !0b11) \| 0b11`（bit0=`En`、bit1=`Periodic`、`[63:2]`=`InitVal>>2`）；中断用 `TICLR(0x44)` **bit0**（`TI`）写 1 清除 |
| 异常判定 | `ESTAT(0x5)`：`[12:0]` 挂起中断线（定时器是第 11 线，与 `ECFG(0x4)` 的行号一致），`[21:16]` ECode（`0xb`=syscall、`0xe`=特权指令错…） |
| 外部中断 | 暂无（`axplat` 串口只实现输出；`ECFG` 只使能时钟线）→ 没有 `has_external_irq` |

这几个数字都被 `const _: () = assert!(..)` 钉住了（`timer.rs` 的 `encode_tcfg`、
`trap_la64/mod.rs` 的 `ESTAT`/`TICLR`/`ECFG` 一致性），改错会直接编译失败。

### 5.3 单一来源清单

| 东西 | 唯一来源 | 以前的样子 |
|------|----------|------------|
| `sigreturn` 跳板字节码 | `crate::trap::sigreturn_trampoline()` | 3 处各抄一份，其中 `execve` 里那份写死 RISC-V 字节 → 龙芯上 `execve` + 信号处理函数 = SIGILL |
| `TrapContext` 布局 | 各 `context.rs` + 各 `trap.S`（由 72 槽断言锁住） | 无约束，靠注释 |
| `TCFG` 编码 | `timer.rs::encode_tcfg` | 内联在 `set_next_trigger` 里，错误编码没有断言拦 |
| 能力判断 | `build.rs` 的两个 cfg | 13 处架构名枚举 |

---

## 6. 新增一个架构（比如 aarch64）的清单

1. **平台配置**：`platconfig/aarch64-qemu-virt.toml`（注意 `phys-memory-size` 要与
   `run-system-qemu.sh` 的 `-m` 一致，页分配器信任这个编译期常量）。
2. **工具脚本**：
   * `compat/tools/build_runner.sh`：加 `case aarch64)` 分支，**总线要选对**
     （QEMU `virt` 上 RISC-V 是 virtio-MMIO、LoongArch 是 virtio-PCI；
     选错的表现是 `axfs` panic "No block device found"）；
   * `compat/tools/run-system-qemu.sh`：加 QEMU 命令行分支（别把 PCI 设备挂到
     `virtio-mmio-bus.N` 上，会 "Bus ... not found"）。
3. **`build.rs`**：为它发出 `has_user_trap`（如果能收外部中断再加 `has_external_irq`）。
   **不要**改上层任何 `cfg`。
4. **`src/trap_<arch>/`**：
   * `context.rs`：`TrapContext` 保持 72 槽（沿用 RISC-V 槽号映射，`x[10..17]=a0..a7`）；
   * `trap.S`：陷入/返回入口，按槽号×8 存现场；
   * `mod.rs`：`init`、`enable_timer_interrupt`、`trap_handler`、`trap_return`、
     `sigreturn_trampoline`、`map_trampoline*`。
5. **`src/main.rs`**：加一条 `#[cfg(target_arch = "aarch64")] #[path = "trap_aarch64/mod.rs"] mod trap;`
   （架构层，允许写架构名）；`timer.rs` 加它的 `set_next_trigger` 分支。
6. **验证顺序**：
   * `make kernel-<arch>` 编过 ⇒ `arch_contract` 契约齐了；
   * 跑 `basic` 套件看能否进用户态（第一个红灯通常是"返回用户态"那段状态字）；
   * 再跑全量，把结果写进 `compat/tools/arch-baseline.tsv`。

> 不需要改 `arch_contract.rs`：它就是用来说明"新架构要提供什么"的。

---

## 7. 调试手册：症状 → 原因

LoongArch 移植期间修掉的 4 个 bug 都属于"症状离原因很远"的类型。这几个症状
再出现时先按这张表查：

| 症状 | 真正的原因 | 定位手段 |
|------|-----------|---------|
| 内核一直在跑，但用户态**一次都进不去**；`println!` 只是变慢 | `TICLR` 中断没清掉（曾写成 `1 << 11`，把 `ESTAT` 的行号当成了 `TICLR` 的位号）→ `ertn` 后立刻再陷入，内核态中断风暴 | `qemu -d int -D /tmp/int.log`，40 秒 1300 万行 `vector = 11`，而 `ertn` 到 PLV3 的计数为 0 |
| 能跑，但**慢得离谱**；`test` 里的 sleep 时间对不上 | `TCFG` 编码错（把 tick 数左移了 2 位）→ 周期变成 4 倍；真实时间 40 ms 才过一个 10 ms 的 tick | 在 `set_next_trigger` 前后打印 `TCFG` 值，对照手册 `[63:2]=InitVal>>2` |
| 用户在**第一条浮点指令**上挂掉（`ECode=0xe`，特权指令错） | `EUEN.FPE` 没开，`f`/`fst.d` 无法执行 | 陷入处理里打印 `EUEN`、`ESTAT`、`ERA`，与 `objdump` 出来的出错指令对照 |
| 系统调用参数莫名其妙、随机 SIGSEGV | `trap_return` 里 `$a0` 在恢复 FP 现场时被覆盖（`fld` 用了 `$a0` 当基址/临时） | 在 `RESTORE_FPRS` 之前 `move $a0, $sp`；再用 `-d int` 对照 `ERA` |

几个常用手法：

```bash
# 1. 中断/异常流水（慢，但能看到"谁在疯狂进内核"）
qemu-system-loongarch64 -machine virt -kernel kernel-la -m 1G -nographic \
    -drive file=$IMG,if=none,format=raw,id=x0 -device virtio-blk-pci,drive=x0 \
    -d int -D /tmp/int.log
grep -c 'vector = 11' /tmp/int.log     # 定时器中断次数，与"真实时间/tick"比对

# 2. 符号地址（kernel-la 是 patch+combine 过的，符号表看未加工的 ELF）
llvm-nm    compat/oscomp-runner/oscomp-runner_loongarch64-qemu-virt.elf | grep -i trap
llvm-objdump -d --start-address=0x... --stop-address=0x... <elf>

# 3. 在陷入处理里打印 CSR（临时，改完记得删；check-dual 会检查残留）
#    ESTAT/ERA/BADV/PRMD 各一个 asm!("csrrd {}, 0x5")
```

`make check-dual` 的静态规则会把 `TEMP-DBG` / `dbg!` / `todo!` 这类临时探针
拦在合并之前——本次移植结束时就漏了一个 `[dbg] test=... entry=... sp=...` 的
warn 没删，正是这条规则抓出来的。

---

## 8. 验证入口

```bash
make check-dual        # 静态规则 + 两个架构各构建一遍（分钟级）
make check-dual-run    # 再加两个架构的 QEMU 全量实跑（十分钟级）
```

等价于：

```bash
compat/tools/check-dual-arch.sh            # 静态 + 构建
compat/tools/check-dual-arch.sh --run      # 再加实跑
compat/tools/check-dual-arch.sh --run --arch loongarch64
compat/tools/check-dual-arch.sh --static-only
```

检查项：

1. **静态**：调试残留、能力 cfg 是否又按架构名硬编码、`sigreturn` 跳板是否
   被复制、架构层文件是否齐全。
2. **构建**：`make kernel-rv` + `make kernel-la`。`arch_contract.rs` 的契约
   trait 在这里把关。
3. **实跑**（`--run`）：两个架构各跑一次 QEMU，要求
   * 日志里出现 `All test suites completed!`（说明跑到了结尾，而不是中途
     panic / 卡死）；
   * PASS/FAIL 数与 `compat/tools/arch-baseline.tsv` 的基线比对
     （`PASS >=` 基线、`FAIL <=` 基线）。

日志与基线：

| 文件 | 内容 |
|------|------|
| `/tmp/check-dual-build-<arch>.log` | 各架构构建日志 |
| `/tmp/check-dual-run-<arch>.log` | 各架构 QEMU 完整输出 |
| `compat/tools/arch-baseline.tsv` | PASS/FAIL 基线（每架构一行） |

当作 pre-commit / CI 用（退出码非 0 即失败）：

```bash
git diff --cached --name-only | grep -q '^compat/oscomp-runner/' && make check-dual
```

---

## 9. 已知缺口（有意留着的，不是 bug）

| 缺口 | 现状 | 影响 / 后续 |
|------|------|------------|
| LoongArch 无外部中断 | 没有 `has_external_irq`；`read(0, ..)` 恒返回 0 | 需要给 `axplat` 的 16550 接上 RX 中断并接一个 `ECFG` 线；届时删掉这个缺口即可，上层无需改（能力 cfg 会自动翻开） |
| `EUEN.SXE` 故意关着 | 只开了 `FPE`；LSX（128 位）指令会触发 `SXD` | 要支持 LSX 得把 `TrapContext.fp` 扩到 128 位并同步改 `trap.S`（会破坏 72 槽 ABI，属于大改） |
| 每个用例泄漏约 600 页（~2.4 MiB） | `pages used` 从 5265 涨到 41009 | 1 GiB 下能跑完全量；跑 LTP 规模前必须查（候选：memfs 覆盖 `libc.so.6` 未释放、`reap_now` 的页表/帧引用、`FdTable` 析构顺序） |
| LoongArch 全量 80 PASS / 34 FAIL | 未分类 | 先同一批用例在 RISC-V 上跑一遍，把"架构缺口"和"共享 runner/rootfs 限制"分开（已知 FAIL 码：127 缺动态依赖、139 `mmap` SIGSEGV、`-100`、`1`） |
| RISC-V 全量基线缺失 | 上一次全量跑被 `timeout` 打断 | 补一次完整跑后把数字写进 `arch-baseline.tsv`，之后 `--run` 才能对 RISC-V 做回归判定 |
| RISC-V 默认开着 per-trap trace，LoongArch 默认关 | `main.rs` 只对 loongarch64 调了 `trace::set_verbose(false)` | 每次 trap 三行串口输出，RV 全量跑要几小时（20 分钟才过 5 个套件）。快速回归用 `RUNNER_ONLY=basic make kernel-rv` + `FS_IMG=... run-system-qemu.sh riscv64`（basic 套件 64 PASS / 0 FAIL）。彻底解法是把 `trace::set_verbose` 改成读环境变量、两边默认关（会改变 RV 现有输出，需要重新做一轮基线） |
