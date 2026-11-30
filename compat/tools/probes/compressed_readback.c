/*
 * RV64 cold-page restore probe. Build with -nostdlib -static -O2
 * -fno-builtin -fno-stack-protector -Wl,-Ttext-segment=0x10000.
 * Set RESTORE_RANDOM to 1 for a permuted scan. Use /glibc/basic/brk
 * in a scratch image, with matching RAM in QEMU and the platform config.
 */
#ifndef RESTORE_RANDOM
#define RESTORE_RANDOM 0
#endif

enum {
    PAGE = 4096, MIB = 1 << 20, SIZE = 64 * MIB, PAGES = SIZE / PAGE,
    PROT_NONE = 0, PROT_READ = 1, PROT_WRITE = 2,
    MAP_PRIVATE = 2, MAP_ANONYMOUS = 0x20, MAP_FIXED_NOREPLACE = 0x100000,
    MADV_PAGEOUT = 21, SIGCHLD = 17, SIGSEGV = 11,
    SYS_WRITE = 64, SYS_EXIT = 93, SYS_CLOCK_GETTIME = 113, SYS_CLONE = 220,
    SYS_MMAP = 222, SYS_MPROTECT = 226, SYS_MADVISE = 233, SYS_WAIT4 = 260,
};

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

static void metric(const char *key, unsigned long value) {
    char line[48];
    char *out = line + sizeof(line);
    *--out = 0;
    *--out = '\n';
    do {
        *--out = '0' + value % 10;
        value /= 10;
    } while (value);
    long len = 0;
    while (key[len]) ++len;
    while (len) *--out = key[--len];
    print(out);
}

static __attribute__((noreturn)) void quit(int code) {
    syscall(SYS_EXIT, code, 0, 0, 0, 0, 0);
    for (;;) asm volatile("unimp");
}

static __attribute__((noreturn)) void fail(const char *message) {
    print(message);
    quit(1);
}

static unsigned long usec(void) {
    long ts[2];
    if (syscall(SYS_CLOCK_GETTIME, 1, (long)ts, 0, 0, 0, 0) != 0)
        fail("RESTORE_FAIL clock_gettime\n");
    return ts[0] * 1000000UL + ts[1] / 1000;
}

static volatile unsigned char *map(long base, long len) {
    if (syscall(SYS_MMAP, base, len, PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0) != base)
        fail("RESTORE_FAIL mmap\n");
    return (void *)base;
}

static void pageout(volatile unsigned char *data, long len) {
    if (syscall(SYS_MADVISE, (long)data, len, MADV_PAGEOUT, 0, 0, 0) != 0)
        fail("RESTORE_FAIL madvise\n");
}

static unsigned char pattern(long page) {
    return 1 + page % 251;
}

static void check_guard(void) {
    volatile unsigned char *area = map(0x2010000000L, 16 * PAGE);
    for (long i = 0; i < 16; ++i) area[i * PAGE] = pattern(i);
    pageout(area, 16 * PAGE);
    volatile unsigned char *guard = area + 4 * PAGE;
    if (syscall(SYS_MPROTECT, (long)guard, PAGE, PROT_NONE, 0, 0, 0) != 0)
        fail("RESTORE_FAIL mprotect guard\n");
    for (long i = 0; i < 4; ++i)
        if (area[i * PAGE] != pattern(i)) fail("RESTORE_FAIL pre-guard contents\n");

    long child = syscall(SYS_CLONE, SIGCHLD, 0, 0, 0, 0, 0);
    if (child == 0) quit(*guard);
    int status = 0;
    if (child < 0 || syscall(SYS_WAIT4, child, (long)&status, 0, 0, 0, 0) != child ||
        (status & 0x7f) != SIGSEGV)
        fail("RESTORE_FAIL guard became readable\n");
    if (syscall(SYS_MPROTECT, (long)guard, PAGE, PROT_READ, 0, 0, 0) != 0 ||
        *guard != pattern(4) || guard[PAGE] != pattern(5))
        fail("RESTORE_FAIL post-guard contents\n");
}

void _start(void) {
    volatile unsigned char *data = map(0x2000000000L, SIZE);
    for (long i = 0; i < PAGES; ++i) data[i * PAGE] = pattern(i);
    pageout(data, SIZE);

    unsigned long start = usec();
    for (long i = 0; i < PAGES; ++i) {
        /* This odd stride visits every page without adjacent accesses. */
        long page = RESTORE_RANDOM ? (i * 8191) & (PAGES - 1) : i;
        if (data[page * PAGE] != pattern(page)) fail("RESTORE_FAIL wrong data\n");
    }
    metric("RESTORE_READ_US ", usec() - start);
    check_guard();
    print("RESTORE_PASS\n");
    quit(0);
}
