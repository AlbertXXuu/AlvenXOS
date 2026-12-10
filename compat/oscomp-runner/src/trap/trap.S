.altmacro
.macro SAVE_GP n
    sd x\n, \n*8(sp)
.endm
.macro LOAD_GP n
    ld x\n, \n*8(sp)
.endm
// Floating-point registers live after the 39 integer state words (see
// `TrapContext` in `context.rs`): f[n] is at index 39+n, fcsr at index 71.
.macro SAVE_FP n
    fsd f\n, (39+\n)*8(sp)
.endm
.macro LOAD_FP n
    fld f\n, (39+\n)*8(sp)
.endm
    .section .text.trampoline
    .globl __alltraps
    .globl __restore
    .globl __alltraps_k
    .globl __restore_k
    // The trampoline page is mapped at TRAMPOLINE and stvec points at it,
    // so __alltraps must be exactly at the beginning of a 4 KiB page.
    // With only .align 2 it landed at offset 0xde8, making stvec execute
    // unrelated instructions at the page start.
    .align 12
__alltraps:
    csrrw sp, sscratch, sp
    # now sp->*TrapContext in user space, sscratch->user stack
    # save other general purpose registers
    sd x1, 1*8(sp)
    # skip sp(x2), we will save it later
    sd x3, 3*8(sp)
    # Save the user tp (x4); glibc uses tp for TLS. Kernel per-CPU
    # state uses gp, which is restored separately below.
    sd x4, 4*8(sp)
    # save x5~x31
    .set n, 5
    .rept 27
        SAVE_GP %n
        .set n, n+1
    .endr
    # we can use t0/t1/t2 freely, because they have been saved in TrapContext
    csrr t0, sstatus
    csrr t1, sepc
    sd t0, 32*8(sp)
    sd t1, 33*8(sp)
    # read user stack from sscratch and save it in TrapContext
    csrr t2, sscratch
    sd t2, 2*8(sp)
    # ---- floating-point state ----
    # `sstatus.FS` (bits 14:13) must be non-zero before any f instruction is
    # executed: with FS == Off the CPU raises an illegal-instruction trap.
    # User tasks are created with FS = Initial, so their FP registers are
    # always saved here; a trap that arrives before the FPU was enabled
    # (FS == Off) simply leaves the all-zero FP area untouched.
    csrr t0, sstatus
    srli t0, t0, 13
    andi t0, t0, 0x3
    beqz t0, 1f
    # The crate is assembled with the target's default extensions; spell out
    # `+d` so the FP instructions are accepted regardless of how the
    # assembler was invoked.
    .option push
    .option arch, +d
    .set n, 0
    .rept 32
        SAVE_FP %n
        .set n, n+1
    .endr
    frcsr t0
    sd t0, 71*8(sp)
    .option pop
1:
    # Restore the kernel thread pointer and (critically) the kernel gp /
    # per-CPU base before running Rust trap code. User glibc owns gp.
    ld tp, 37*8(sp)
    ld gp, 38*8(sp)
    # load kernel_satp into t0
    ld t0, 34*8(sp)
    # load trap_handler into t1
    ld t1, 36*8(sp)
    # move to kernel_sp
    ld sp, 35*8(sp)
    # switch to kernel space
    csrw satp, t0
    sfence.vma
    # jump to trap_handler
    jr t1

__restore:
    # a0: *TrapContext in user space(Constant); a1: user space token
    # switch to user space
    csrw satp, a1
    sfence.vma
    csrw sscratch, a0
    mv sp, a0
    # Rust can block on address-space locks and resume on a different hart.
    # Save the actual hart's kernel registers after the last scheduling point.
    sd tp, 37*8(sp)
    sd gp, 38*8(sp)
    # now sp points to TrapContext in user space, start restoring based on it
    # restore sstatus/sepc
    ld t0, 32*8(sp)
    ld t1, 33*8(sp)
    # 阶段 8 修正：写 sstatus 之前先把 SIE 清零、把 SPIE 置 1。
    #
    # sret 会用 SPIE 恢复 U-mode 下的中断使能，所以 U-mode 仍然是开中断的；
    # 但如果直接 `csrw sstatus`（此时 sstatus.SIE 可能为 1），从这一刻到 sret
    # 之间我们就**带着中断**在 trampoline 里跑：定时器一旦在这几个指令里到达，
    # CPU 会跳到 __alltraps，而这时 sscratch 已经指向 TrapContext、sp 也被
    # 改成了 TrapContext（mv sp, a0）—— 于是 trampoline 自己的现场被当成
    # "用户态现场"保存下来（用户寄存器，尤其是 sp，全被覆盖），返回用户态后
    # 立刻 SIGSEGV（曾经表现为 basic/brk、basic/unlink 随机崩在 ld.so 里）。
    andi t0, t0, -3
    ori t0, t0, 0x20
    csrw sstatus, t0
    csrw sepc, t1
    # ---- restore the floating-point state ----
    # `sstatus` has just been restored, so FS now reflects the saved value.
    # t0 is only used as scratch here; x5 is reloaded from the context below.
    srli t0, t0, 13
    andi t0, t0, 0x3
    beqz t0, 2f
    .option push
    .option arch, +d
    .set n, 0
    .rept 32
        LOAD_FP %n
        .set n, n+1
    .endr
    ld t0, 71*8(sp)
    fscsr t0
    .option pop
2:
    # restore general purpose registers except x0/sp/tp
    ld x1, 1*8(sp)
    ld x3, 3*8(sp)
    ld x4, 4*8(sp)
    .set n, 5
    .rept 27
        LOAD_GP %n
        .set n, n+1
    .endr
    # back to user stack
    ld sp, 2*8(sp)
    sret

    .align 2
__alltraps_k:
    addi sp, sp, -34*8
    sd x1, 1*8(sp)
    sd x3, 3*8(sp)
    .set n, 5
    .rept 27
        SAVE_GP %n
        .set n, n+1
    .endr
    csrr t0, sstatus
    csrr t1, sepc
    sd t0, 32*8(sp)
    sd t1, 33*8(sp)
    mv a0, sp
    csrr t2, sscratch
    jalr t2

__restore_k:
    ld t0, 32*8(sp)
    ld t1, 33*8(sp)
    csrw sstatus, t0
    csrw sepc, t1
    ld x1, 1*8(sp)
    ld x3, 3*8(sp)
    .set n, 5
    .rept 27
        LOAD_GP %n
        .set n, n+1
    .endr
    addi sp, sp, 34*8
    sret
