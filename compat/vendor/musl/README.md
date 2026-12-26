# RV64 musl userspace interpreter

The source archive is the unmodified [musl 1.2.5 release](https://musl.libc.org/releases/musl-1.2.5.tar.gz), with SHA-256 `a9a118bbe84d8764da0ea0d28b3ab3fae8477fc7e4085d90102b8596fc7c75e4`. The complete upstream notices are in `musl-1.2.5/COPYRIGHT` inside the archive and in the `.musl-copyright` section of the generated guest ELF.

RV64 builds use GNU make, Bash, Git and RISC-V Linux GCC/binutils to build a stripped shared musl for the LP64D ABI offline. Set `RISCV64_CROSS_COMPILE` to select another toolchain prefix. The default prefixes tried are `riscv64-linux-gnu-` and `riscv64-linux-musl-`. The executable runs in userspace and supplies musl's dynamic loader and shared libc.

The RV64 build applies `scheduler-abi.patch` to the verified source before compiling. It forwards `sched_setscheduler`, `sched_getscheduler`, `sched_setparam` and `sched_getparam` to the corresponding Linux system calls, preserving kernel return values and musl errno handling.
