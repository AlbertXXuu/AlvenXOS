/* RV64 probe. Build with -nostdlib -static -O2 -Wl,-Ttext-segment=0x10000. */
enum {
    PAGE = 4096, PROT_NONE = 0, PROT_READ = 1, PROT_WRITE = 2,
    MAP_SHARED = 1, MAP_ANONYMOUS = 0x20, MAP_FIXED_NOREPLACE = 0x100000,
    SYS_WRITE = 64, SYS_EXIT = 93, SYS_MUNMAP = 215, SYS_CLONE = 220,
    SYS_MMAP = 222, SYS_MPROTECT = 226, SYS_WAIT4 = 260,
    SIGCHLD = 17, SIGSEGV = 11,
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

static __attribute__((noreturn)) void quit(int code) {
    syscall(SYS_EXIT, code, 0, 0, 0, 0, 0);
    for (;;) asm volatile("unimp");
}

static __attribute__((noreturn)) void fail(const char *message) {
    print(message);
    quit(1);
}

static long protect(volatile unsigned char *page, int prot) {
    return syscall(SYS_MPROTECT, (long)page, PAGE, prot, 0, 0, 0);
}

static long map_shared(long start, long len) {
    return syscall(SYS_MMAP, start, len, PROT_READ | PROT_WRITE,
                   MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
}

static long unmap(long start, long len) {
    return syscall(SYS_MUNMAP, start, len, 0, 0, 0, 0);
}

static int wait_status(long child) {
    int status = -1;
    if (child <= 0 || syscall(SYS_WAIT4, child, (long)&status, 0, 0, 0, 0) != child)
        fail("SHARED_FAIL wait for child\n");
    return status;
}

void _start(void) {
    const long base = 0x2000000000L;
    const long size = 4L << 30;
    const long tail = base + size - PAGE;
    volatile unsigned char *head = (void *)base;
    volatile unsigned char *end = (void *)tail;
    if (map_shared(base, size) != base) fail("SHARED_FAIL sparse mapping\n");
    *head = 31;

    long child = syscall(SYS_CLONE, SIGCHLD, 0, 0, 0, 0, 0);
    if (child == 0) {
        if (*head != 31 || *end != 0) quit(2);
        *head = 47;
        *end = 53; /* The first access to this page occurs after fork. */
        if (protect(end, PROT_NONE) != 0 || protect(end, PROT_READ) != 0) quit(3);
        if (*end != 53 || unmap(base, PAGE) != 0) quit(4);
        quit(0);
    }
    if (wait_status(child)) fail("SHARED_FAIL child could not use the mapping\n");
    if (*head != 47) fail("SHARED_FAIL resident page was copied on write\n");
    if (*end != 53) fail("SHARED_FAIL late page fault lost the shared data\n");
    *end = 57; /* The child's mprotect must not change the parent's permissions. */

    child = syscall(SYS_CLONE, SIGCHLD, 0, 0, 0, 0, 0);
    if (child == 0) {
        if (*end != 57 || protect(end, PROT_READ) != 0) quit(5);
        *end = 60;
        quit(6);
    }
    if ((wait_status(child) & 0x7f) != SIGSEGV || *end != 57)
        fail("SHARED_FAIL shared mapping ignored local write protection\n");

    if (unmap(base, size) != 0 || map_shared(tail, PAGE) != tail)
        fail("SHARED_FAIL cannot reuse the virtual range\n");
    if (*end != 0) fail("SHARED_FAIL new mapping reused old data\n");
    if (unmap(tail, PAGE) != 0) fail("SHARED_FAIL releasing the new mapping\n");
    print("SHARED_ANON_PASS\n");
    quit(0);
}
