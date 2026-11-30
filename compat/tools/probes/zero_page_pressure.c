/*
 * RV64 probe. Build with -nostdlib -static -O2 -fno-builtin
 * -fno-stack-protector -Wl,-Ttext-segment=0x10000 and use /glibc/basic/brk
 * in a scratch image. For the pressure check, set both the platform config
 * and QEMU to 256 MiB of physical memory.
 */
enum {
    PAGE = 4096, MIB = 1 << 20, PROT_READ = 1, PROT_WRITE = 2,
    MAP_PRIVATE = 2, MAP_ANONYMOUS = 0x20, MAP_FIXED_NOREPLACE = 0x100000,
    SYS_CLOSE = 57, SYS_PIPE2 = 59, SYS_READ = 63, SYS_WRITE = 64, SYS_EXIT = 93,
    SYS_MUNMAP = 215, SYS_CLONE = 220, SYS_MMAP = 222, SYS_MPROTECT = 226,
    SYS_WAIT4 = 260, SIGCHLD = 17,
};

#ifndef ZERO_SCAN_MIB
#define ZERO_SCAN_MIB 512
#endif

static long syscall(long number, long a, long b, long c, long d, long e, long f) {
    register long x0 asm("a0") = a;
    register long x1 asm("a1") = b;
    register long x2 asm("a2") = c;
    register long x3 asm("a3") = d;
    register long x4 asm("a4") = e;
    register long x5 asm("a5") = f;
    register long nr asm("a7") = number;
    asm volatile("ecall" : "+r"(x0) : "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(x5), "r"(nr) : "memory");
    return x0;
}

static void print(const char *str) {
    long len = 0;
    while (str[len]) ++len;
    syscall(SYS_WRITE, 1, (long)str, len, 0, 0, 0);
}

static __attribute__((noreturn)) void quit(int code) {
    syscall(SYS_EXIT, code, 0, 0, 0, 0, 0);
    for (;;) asm volatile("unimp");
}

static __attribute__((noreturn)) void fail(const char *message) {
    print(message);
    quit(1);
}

static long map_private(long start, long len, int prot) {
    return syscall(SYS_MMAP, start, len, prot,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
}

void _start(void) {
    const long base = 0x2000000000L;
    const long size = (long)ZERO_SCAN_MIB * MIB;
    volatile unsigned char *data = (void *)base;
    if (map_private(base, size, PROT_READ) != base) fail("ZERO_FAIL reservation\n");

    print("ZERO_SCAN_START\n");
    for (long off = 0; off < size; off += PAGE) {
        if (data[off] != 0) fail("ZERO_FAIL nonzero initial byte\n");
        if (off == 128L * MIB - PAGE) print("ZERO_SCAN_128_MIB\n");
    }
    print("ZERO_SCAN_COMPLETE\n");

    if (syscall(SYS_MPROTECT, base, size, PROT_READ | PROT_WRITE, 0, 0, 0) != 0)
        fail("ZERO_FAIL granting write access\n");
    data[0] = 19;
    data[size - PAGE] = 23;
    if (data[PAGE] != 0 || data[size / 2] != 0)
        fail("ZERO_FAIL user writes changed zero aliases\n");

    /* Kernel copies must materialize both pages in a cross-page buffer. */
    int pipe_fds[2];
    if (syscall(SYS_PIPE2, (long)pipe_fds, 0, 0, 0, 0, 0) != 0 ||
        syscall(SYS_WRITE, pipe_fds[1], (long)"test", 4, 0, 0, 0) != 4)
        fail("ZERO_FAIL preparing pipe data\n");
    volatile unsigned char *buffer = data + 5 * PAGE - 2;
    if (syscall(SYS_READ, pipe_fds[0], (long)buffer, 4, 0, 0, 0) != 4 ||
        buffer[0] != 't' || buffer[1] != 'e' || buffer[2] != 's' || buffer[3] != 't')
        fail("ZERO_FAIL kernel write across zero pages\n");
    syscall(SYS_CLOSE, pipe_fds[0], 0, 0, 0, 0, 0);
    syscall(SYS_CLOSE, pipe_fds[1], 0, 0, 0, 0, 0);
    if (data[PAGE] != 0 || buffer[-1] != 0 || buffer[4] != 0)
        fail("ZERO_FAIL kernel writes leaked to other bytes\n");

    long child = syscall(SYS_CLONE, SIGCHLD, 0, 0, 0, 0, 0);
    if (child == 0) {
        if (data[0] != 19 || data[size - PAGE] != 23 || data[PAGE] != 0) quit(2);
        data[0] = 28;
        data[PAGE] = 29;
        if (data[2 * PAGE] != 0) quit(3);
        quit(0);
    }
    int status = -1;
    if (child < 0 || syscall(SYS_WAIT4, child, (long)&status, 0, 0, 0, 0) != child ||
        status || data[0] != 19 || data[PAGE] != 0)
        fail("ZERO_FAIL fork or parent/child isolation\n");

    if (syscall(SYS_MUNMAP, base, size, 0, 0, 0, 0) != 0 ||
        map_private(base, PAGE, PROT_READ) != base || data[0] != 0)
        fail("ZERO_FAIL freeing or reusing the range\n");
    print("ZERO_PRESSURE_PASS\n");
    quit(0);
}
