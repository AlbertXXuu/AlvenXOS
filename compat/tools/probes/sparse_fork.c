/* RV64 scale probe. Build with -nostdlib -static -O2 -Wl,-Ttext-segment=0x10000. */
enum {
    PAGE = 4096, PROT_READ = 1, PROT_WRITE = 2,
    MAP_PRIVATE = 2, MAP_ANONYMOUS = 0x20, MAP_FIXED_NOREPLACE = 0x100000,
    SYS_WRITE = 64, SYS_EXIT = 93, SYS_CLOCK_GETTIME = 113, SYS_MUNMAP = 215,
    SYS_CLONE = 220, SYS_MMAP = 222, SYS_MPROTECT = 226, SYS_WAIT4 = 260,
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

static void metric(const char *name, unsigned long us) {
    char digits[64];
    char *out = digits + sizeof(digits);
    *--out = 0;
    *--out = '\n';
    do {
        *--out = '0' + us % 10;
        us /= 10;
    } while (us);
    long len = 0;
    while (name[len]) ++len;
    while (len) *--out = name[--len];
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
        fail("SPARSE_FAIL clock_gettime\n");
    return ts[0] * 1000000UL + ts[1] / 1000;
}

static long map(long addr, long size) {
    return syscall(SYS_MMAP, addr, size, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
}

void _start(void) {
    const long base = 0x2000000000L;
    const long size = 16L << 30;
    volatile unsigned char *first = (void *)base;
    volatile unsigned char *middle = (void *)(base + size / 2);
    volatile unsigned char *last = (void *)(base + size - PAGE);

    unsigned long start = usec();
    if (map(base, size) != base) fail("SPARSE_FAIL mapping 16 GiB\n");
    unsigned long map_time = usec() - start;
    *first = 71;
    *last = 72;

    start = usec();
    long child = syscall(SYS_CLONE, 17, 0, 0, 0, 0, 0);
    if (child == 0) {
        if (*first != 71 || *last != 72 || *middle != 0) quit(2);
        *first = 91;
        *middle = 92;
        *last = 93;
        quit(0);
    }
    int status = -1;
    if (child < 0 || syscall(SYS_WAIT4, child, (long)&status, 0, 0, 0, 0) != child || status)
        fail("SPARSE_FAIL child could not use the inherited range\n");
    unsigned long fork_time = usec() - start;
    if (*first != 71 || *last != 72 || *middle != 0)
        fail("SPARSE_FAIL child writes changed the parent\n");

    /* Split the original area and exercise both retained sides. */
    long middle_addr = base + size / 2;
    if (syscall(SYS_MPROTECT, middle_addr, PAGE, PROT_READ, 0, 0, 0) != 0)
        fail("SPARSE_FAIL splitting a lazy area via mprotect\n");
    if (syscall(SYS_MUNMAP, middle_addr, PAGE, 0, 0, 0, 0) != 0)
        fail("SPARSE_FAIL punching a hole in the mapping\n");
    if (map(middle_addr, PAGE) != middle_addr || *middle != 0 || *first != 71 || *last != 72)
        fail("SPARSE_FAIL remapping a hole changed the retained pages\n");

    start = usec();
    if (syscall(SYS_MPROTECT, base, size, PROT_READ, 0, 0, 0) != 0 ||
        syscall(SYS_MUNMAP, base, size, 0, 0, 0, 0) != 0)
        fail("SPARSE_FAIL protecting and unmapping the whole range\n");
    unsigned long release_time = usec() - start;
    metric("SPARSE_MMAP_US ", map_time);
    metric("SPARSE_FORK_WAIT_US ", fork_time);
    metric("SPARSE_PROTECT_UNMAP_US ", release_time);
    print("SPARSE_FORK_PASS\n");
    quit(0);
}
