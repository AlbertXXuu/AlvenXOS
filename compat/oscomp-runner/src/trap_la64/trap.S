# LoongArch64 trap entry and return to user mode.
#
# Entry point: `oscomp_trap_entry` (installed into CSR.EENTRY).  `ertn`
# returns to user mode using the PRMD/ERA pair restored by `__restore`.
#
# Frame layout (see `context.rs`): the `TrapContext` record is indexed in
# 8-byte slots, with LoongArch GPRs mapped onto the RISC-V slot numbers the
# rest of the kernel expects:
#
#   x[1]=$ra  x[2]=$sp  x[3]=$t0  x[4]=$tp  x[5..9]=$t1..$t5
#   x[10..17]=$a0..$a7  x[18..20]=$t6..$t8  x[21]=$r21  x[22]=$fp
#   x[23..31]=$s0..$s8  x[32]=PRMD  x[33]=ERA  x[34]=kernel page table
#   x[35]=kernel sp  x[36]=trap_handler  x[37]=kernel $tp  x[38]=kernel $r21
#   x[39..70]=$f0..$f31  x[71]=FCSR (low 32) and FCC (bits 39:32)
#
# Two entry paths, distinguished by PRMD.PPLV (which the CPU copies from
# CRMD.PLV on exception entry):
#
#   * from user mode: the frame lives in the task's trap-context *page*; its
#     kernel-mapped address is kept in KSAVE_KSP, which `__restore` refreshes
#     on every return to user mode.  The kernel stack comes from x[35].
#   * from kernel mode: the frame is carved out of the current kernel stack
#     and the handler returns through the same stack frame.

.ifndef LA_TRAP_MACROS_FLAG
.equ LA_TRAP_MACROS_FLAG, 1

# CSR numbers used by the trap code.
.equ LA_CSR_PRMD,       0x1
.equ LA_CSR_EUEN,       0x2
.equ LA_CSR_ECFG,       0x4
.equ LA_CSR_ESTAT,      0x5
.equ LA_CSR_ERA,        0x6
.equ LA_CSR_BADV,       0x7
.equ LA_CSR_EENTRY,     0xc
.equ LA_CSR_PGDL,       0x19
.equ LA_CSR_TICLR,      0x44

# Kernel scratch registers ($ks0..$ks3 in the manual).
.equ KSAVE_KSP,         0x30
.equ KSAVE_TEMP,        0x31
.equ KSAVE_R21,         0x32
.equ KSAVE_TP,          0x33

.equ EUEN_FPE,          0x1

# Trap-context slot indices (multiplied by 8 by the STD/LDD macros) and byte
# offsets (used by the FP loads/stores, which take a real byte offset).
.equ TC_ERA,            33
.equ TC_PRMD,           32
.equ TC_KSP,            35
.equ TC_HANDLER,        36
.equ TC_KTP,            37
.equ TC_KR21,           38
.equ TC_FCSR_BYTES,     71*8
.equ TC_FPR,            39*8
.equ TRAPFRAME_SIZE,    72*8

.macro STD rd, off
    st.d    \rd, $sp, \off*8
.endm

.macro LDD rd, off
    ld.d    \rd, $sp, \off*8
.endm

# Save every GPR except $sp (already stored) and $ra/$tp/$t0, which the caller
# stores itself.  Does not clobber any register it stores.
.macro SAVE_GPRS
    STD     $ra,  1
    STD     $tp,  4
    STD     $t1,  5
    STD     $t2,  6
    STD     $t3,  7
    STD     $t4,  8
    STD     $t5,  9
    STD     $a0,  10
    STD     $a1,  11
    STD     $a2,  12
    STD     $a3,  13
    STD     $a4,  14
    STD     $a5,  15
    STD     $a6,  16
    STD     $a7,  17
    STD     $t6,  18
    STD     $t7,  19
    STD     $t8,  20
    STD     $r21, 21
    STD     $fp,  22
    STD     $s0,  23
    STD     $s1,  24
    STD     $s2,  25
    STD     $s3,  26
    STD     $s4,  27
    STD     $s5,  28
    STD     $s6,  29
    STD     $s7,  30
    STD     $s8,  31
.endm

# Spill the FP file, but only when the FPU is actually enabled: `fst.d` with
# EUEN.FPE = 0 raises an instruction-not-existent exception, i.e. the trap
# handler would trap on itself.
.macro SAVE_FPRS
    csrrd   $t2, LA_CSR_EUEN
    andi    $t2, $t2, EUEN_FPE
    beqz    $t2, .Lno_fpr_save\@
    movfcsr2gr $t2, $fcsr0
    bstrpick.d $t2, $t2, 31, 0
    .irp bit,0,1,2,3,4,5,6,7
        movcf2gr $t3, $fcc\bit
        bstrins.d $t2, $t3, (32 + \bit), (32 + \bit)
    .endr
    STD     $t2, 71
    fst.d   $f0,  $sp, TC_FPR + 0*8
    fst.d   $f1,  $sp, TC_FPR + 1*8
    fst.d   $f2,  $sp, TC_FPR + 2*8
    fst.d   $f3,  $sp, TC_FPR + 3*8
    fst.d   $f4,  $sp, TC_FPR + 4*8
    fst.d   $f5,  $sp, TC_FPR + 5*8
    fst.d   $f6,  $sp, TC_FPR + 6*8
    fst.d   $f7,  $sp, TC_FPR + 7*8
    fst.d   $f8,  $sp, TC_FPR + 8*8
    fst.d   $f9,  $sp, TC_FPR + 9*8
    fst.d   $f10, $sp, TC_FPR + 10*8
    fst.d   $f11, $sp, TC_FPR + 11*8
    fst.d   $f12, $sp, TC_FPR + 12*8
    fst.d   $f13, $sp, TC_FPR + 13*8
    fst.d   $f14, $sp, TC_FPR + 14*8
    fst.d   $f15, $sp, TC_FPR + 15*8
    fst.d   $f16, $sp, TC_FPR + 16*8
    fst.d   $f17, $sp, TC_FPR + 17*8
    fst.d   $f18, $sp, TC_FPR + 18*8
    fst.d   $f19, $sp, TC_FPR + 19*8
    fst.d   $f20, $sp, TC_FPR + 20*8
    fst.d   $f21, $sp, TC_FPR + 21*8
    fst.d   $f22, $sp, TC_FPR + 22*8
    fst.d   $f23, $sp, TC_FPR + 23*8
    fst.d   $f24, $sp, TC_FPR + 24*8
    fst.d   $f25, $sp, TC_FPR + 25*8
    fst.d   $f26, $sp, TC_FPR + 26*8
    fst.d   $f27, $sp, TC_FPR + 27*8
    fst.d   $f28, $sp, TC_FPR + 28*8
    fst.d   $f29, $sp, TC_FPR + 29*8
    fst.d   $f30, $sp, TC_FPR + 30*8
    fst.d   $f31, $sp, TC_FPR + 31*8
.Lno_fpr_save\@:
.endm

# Restore the FP file from the frame pointed to by $a0.
.macro RESTORE_FPRS
    csrrd   $t2, LA_CSR_EUEN
    andi    $t2, $t2, EUEN_FPE
    beqz    $t2, .Lno_fpr_restore\@
    fld.d   $f0,  $a0, TC_FPR + 0*8
    fld.d   $f1,  $a0, TC_FPR + 1*8
    fld.d   $f2,  $a0, TC_FPR + 2*8
    fld.d   $f3,  $a0, TC_FPR + 3*8
    fld.d   $f4,  $a0, TC_FPR + 4*8
    fld.d   $f5,  $a0, TC_FPR + 5*8
    fld.d   $f6,  $a0, TC_FPR + 6*8
    fld.d   $f7,  $a0, TC_FPR + 7*8
    fld.d   $f8,  $a0, TC_FPR + 8*8
    fld.d   $f9,  $a0, TC_FPR + 9*8
    fld.d   $f10, $a0, TC_FPR + 10*8
    fld.d   $f11, $a0, TC_FPR + 11*8
    fld.d   $f12, $a0, TC_FPR + 12*8
    fld.d   $f13, $a0, TC_FPR + 13*8
    fld.d   $f14, $a0, TC_FPR + 14*8
    fld.d   $f15, $a0, TC_FPR + 15*8
    fld.d   $f16, $a0, TC_FPR + 16*8
    fld.d   $f17, $a0, TC_FPR + 17*8
    fld.d   $f18, $a0, TC_FPR + 18*8
    fld.d   $f19, $a0, TC_FPR + 19*8
    fld.d   $f20, $a0, TC_FPR + 20*8
    fld.d   $f21, $a0, TC_FPR + 21*8
    fld.d   $f22, $a0, TC_FPR + 22*8
    fld.d   $f23, $a0, TC_FPR + 23*8
    fld.d   $f24, $a0, TC_FPR + 24*8
    fld.d   $f25, $a0, TC_FPR + 25*8
    fld.d   $f26, $a0, TC_FPR + 26*8
    fld.d   $f27, $a0, TC_FPR + 27*8
    fld.d   $f28, $a0, TC_FPR + 28*8
    fld.d   $f29, $a0, TC_FPR + 29*8
    fld.d   $f30, $a0, TC_FPR + 30*8
    fld.d   $f31, $a0, TC_FPR + 31*8
    ld.d    $t2,  $a0, TC_FCSR_BYTES
    movgr2fcsr $fcsr0, $t2
    .irp bit,0,1,2,3,4,5,6,7
        bstrpick.d $t3, $t2, (32 + \bit), (32 + \bit)
        movgr2cf $fcc\bit, $t3
    .endr
.Lno_fpr_restore\@:
.endm

.endif

.section .text
.balign 4096
.globl oscomp_trap_entry
oscomp_trap_entry:
    # Free up $t0: its value goes to the kernel scratch register.
    csrwr   $t0, KSAVE_TEMP
    csrrd   $t0, LA_CSR_PRMD
    andi    $t0, $t0, 0x3
    bnez    $t0, .Lfrom_user

# ---------------------------------------------------------------- kernel mode
.Lfrom_kernel:
    # Build the frame on the current kernel stack. $t0 already holds PRMD and
    # the original $t0 is in KSAVE_TEMP.
    move    $t0, $sp
    addi.d  $sp, $sp, -TRAPFRAME_SIZE
    STD     $t0, 2                  # x[2] = pre-trap kernel $sp
    csrrd   $t0, KSAVE_TEMP
    STD     $t0, 3                  # x[3] = original $t0
    SAVE_GPRS
    csrrd   $t0, LA_CSR_ERA
    csrrd   $t1, LA_CSR_PRMD
    STD     $t0, 33                 # x[33] = ERA
    STD     $t1, 32                 # x[32] = PRMD
    SAVE_FPRS

    move    $a0, $sp
    bl      la64_trap_from_kernel

    # Restore everything the handler may have clobbered.
    LDD     $t1, 33
    LDD     $t2, 32
    csrwr   $t1, LA_CSR_ERA
    csrwr   $t2, LA_CSR_PRMD
    # `RESTORE_FPRS` reads the frame through `$a0` (the register `__restore`
    # uses), but `$a0` is caller-saved and the `bl` above clobbered it: put the
    # frame base back before touching the FP file.
    #
    # Symptom when this is missing and the FPU is enabled: the first
    # `fld.d $f0, $a0, 312` faults with `badv = 0x138` (312), a "page invalid
    # on load" exception raised from inside the trap entry itself.
    move    $a0, $sp
    RESTORE_FPRS
    LDD     $ra,  1
    LDD     $tp,  4
    LDD     $t0,  3
    LDD     $t1,  5
    LDD     $t2,  6
    LDD     $t3,  7
    LDD     $t4,  8
    LDD     $t5,  9
    LDD     $a0,  10
    LDD     $a1,  11
    LDD     $a2,  12
    LDD     $a3,  13
    LDD     $a4,  14
    LDD     $a5,  15
    LDD     $a6,  16
    LDD     $a7,  17
    LDD     $t6,  18
    LDD     $t7,  19
    LDD     $t8,  20
    LDD     $r21, 21
    LDD     $fp,  22
    LDD     $s0,  23
    LDD     $s1,  24
    LDD     $s2,  25
    LDD     $s3,  26
    LDD     $s4,  27
    LDD     $s5,  28
    LDD     $s6,  29
    LDD     $s7,  30
    LDD     $s8,  31
    # The frame base register is restored last.
    LDD     $sp,  2
    ertn

# ------------------------------------------------------------------ user mode
.Lfrom_user:
    # $sp is still the user stack and KSAVE_TEMP holds the user's $t0.
    move    $t0, $sp
    csrrd   $sp, KSAVE_KSP          # $sp = trap-context frame (kernel VA)
    STD     $t0, 2                  # x[2] = user $sp
    csrrd   $t0, KSAVE_TEMP
    STD     $t0, 3                  # x[3] = user $t0
    SAVE_GPRS
    csrrd   $t0, LA_CSR_ERA
    csrrd   $t1, LA_CSR_PRMD
    STD     $t0, 33                 # x[33] = ERA (user pc)
    STD     $t1, 32                 # x[32] = PRMD
    SAVE_FPRS

    # Enter Rust with the kernel stack, kernel $tp and kernel $r21 taken from
    # the frame: user code owns the originals.
    LDD     $tp,  TC_KTP
    LDD     $r21, TC_KR21
    LDD     $t0,  TC_KSP
    LDD     $t1,  TC_HANDLER
    move    $sp, $t0
    # `trap_handler` never returns: it finishes in `trap_return` -> `__restore`.
    jirl    $ra, $t1, 0

# Return to user mode.
#
#   $a0 = kernel virtual address of the trap-context frame
#   $a1 = user page-table root (PGDL), a physical address
#
# The kernel itself lives in the 0xffff… window that DMW2 maps directly to
# physical memory, so installing the user page table below does not unmap the
# code that follows it.
.section .text
.balign 16
.globl __restore
__restore:
    # The next user-mode trap must find this frame again.
    #
    # `csrwr rd, csr` *exchanges* rd and the CSR, so writing KSAVE_KSP from
    # `$a0` directly would clobber the frame base with the previous KSAVE_KSP
    # value (0 on the first return).  Keep the base in `$a0` and use `$t3`,
    # which is restored from the frame below, as the scratch register.
    move    $t3, $a0
    csrwr   $t3, KSAVE_KSP
    # Install the user page table and drop stale translations.
    csrwr   $a1, LA_CSR_PGDL
    invtlb  0x00, $zero, $zero

    # The frame address is in $a0 here, so the loads below are written out
    # explicitly (the LDD macro uses $sp as its base).
    ld.d    $t1, $a0, 33*8          # ERA
    ld.d    $t2, $a0, 32*8          # PRMD
    csrwr   $t1, LA_CSR_ERA
    csrwr   $t2, LA_CSR_PRMD

    RESTORE_FPRS

    ld.d    $ra,  $a0, 1*8
    ld.d    $sp,  $a0, 2*8
    ld.d    $tp,  $a0, 4*8
    ld.d    $t0,  $a0, 3*8
    ld.d    $t1,  $a0, 5*8
    ld.d    $t2,  $a0, 6*8
    ld.d    $t3,  $a0, 7*8
    ld.d    $t4,  $a0, 8*8
    ld.d    $t5,  $a0, 9*8
    ld.d    $a1,  $a0, 11*8
    ld.d    $a2,  $a0, 12*8
    ld.d    $a3,  $a0, 13*8
    ld.d    $a4,  $a0, 14*8
    ld.d    $a5,  $a0, 15*8
    ld.d    $a6,  $a0, 16*8
    ld.d    $a7,  $a0, 17*8
    ld.d    $t6,  $a0, 18*8
    ld.d    $t7,  $a0, 19*8
    ld.d    $t8,  $a0, 20*8
    ld.d    $r21, $a0, 21*8
    ld.d    $fp,  $a0, 22*8
    ld.d    $s0,  $a0, 23*8
    ld.d    $s1,  $a0, 24*8
    ld.d    $s2,  $a0, 25*8
    ld.d    $s3,  $a0, 26*8
    ld.d    $s4,  $a0, 27*8
    ld.d    $s5,  $a0, 28*8
    ld.d    $s6,  $a0, 29*8
    ld.d    $s7,  $a0, 30*8
    ld.d    $s8,  $a0, 31*8
    # $a0 doubles as the frame base, so restore it last.
    ld.d    $a0,  $a0, 10*8
    ertn

# Writes the current kernel $sp, $tp and $r21 into `*a0` (three `usize`s).
#
# Called from `trap_return()`: Rust inline asm cannot name LoongArch
# registers directly (`$` is its placeholder prefix), so the three moves live
# here instead.
.section .text
.balign 4
.globl la64_save_kernel_regs
la64_save_kernel_regs:
    st.d    $sp,  $a0, 0
    st.d    $tp,  $a0, 8
    st.d    $r21, $a0, 16
    jirl    $zero, $ra, 0

# TLB refill entry (installed into CSR.TLBRENTRY).  Without it the first
# hardware page walk miss would jump to address 0.
.section .text
.balign 4096
.globl oscomp_tlb_refill
oscomp_tlb_refill:
    csrwr   $t0, 0x8b               # TLBRSAVE
    csrrd   $t0, 0x1b               # PGD
    lddir   $t0, $t0, 3
    lddir   $t0, $t0, 2
    lddir   $t0, $t0, 1
    ldpte   $t0, 0
    ldpte   $t0, 1
    tlbfill
    csrrd   $t0, 0x8b               # TLBRSAVE
    ertn

# Copied into the executable signal trampoline page for each address space.
.section .rodata.oscomp_la64_sigreturn,"a",@progbits
.balign 4
.globl oscomp_la64_sigreturn
.type oscomp_la64_sigreturn, @object
oscomp_la64_sigreturn:
    addi.d  $a7, $zero, 139
    syscall 0
.size oscomp_la64_sigreturn, . - oscomp_la64_sigreturn
