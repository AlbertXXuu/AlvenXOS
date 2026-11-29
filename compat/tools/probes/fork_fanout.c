/*
 * RV64 process fan-out probe. Compile with -nostdlib -static -O2
 * -fno-builtin -fno-stack-protector -Wl,-Ttext-segment=0x10000.
 * Put the ELF at /glibc/basic/brk in a scratch image. Configure both the
 * kernel and QEMU for 128 MiB RAM for the capacity comparison.
 */
enum {
    PAGE = 4096, MIB = 1 << 20, HOT_SIZE = 2 * MIB,
    CHUNK_SIZE = 32 * MIB, COLD_SIZE = 192 * MIB,
    PROT_READ = 1, PROT_WRITE = 2,
    MAP_PRIVATE = 2, MAP_ANONYMOUS = 0x20, MAP_FIXED_NOREPLACE = 0x100000,
    MADV_PAGEOUT = 21,
    SYS_PIPE2 = 59, SYS_READ = 63, SYS_WRITE = 64, SYS_EXIT = 93,
    SYS_CLOCK_GETTIME = 113, SYS_SYSINFO = 179, SYS_CLONE = 220, SYS_MMAP = 222,
    SYS_MADVISE = 233, SYS_WAIT4 = 260, SIGCHLD = 17,
};

#ifndef FANOUT_CHILDREN
#define FANOUT_CHILDREN 96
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

static void metric(const char *key, unsigned long value) {
    char line[64];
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
        fail("FANOUT_FAIL clock_gettime\n");
    return ts[0] * 1000000UL + ts[1] / 1000;
}

/* The runner's sysinfo fields measure its kernel byte heap. */
static unsigned long heap_used_kib(void) {
    unsigned long info[14];
    if (syscall(SYS_SYSINFO, (long)info, 0, 0, 0, 0, 0) != 0)
        fail("FANOUT_FAIL sysinfo\n");
    return (info[4] - info[5]) / 1024;
}

static unsigned char pattern(long page) {
    return 1 + page % 251;
}

static void fill_cold(volatile unsigned char *data) {
    for (long begin = 0; begin < COLD_SIZE; begin += CHUNK_SIZE) {
        for (long off = begin; off < begin + CHUNK_SIZE; off += PAGE) {
            unsigned char value = pattern(off / PAGE);
            if ((off / PAGE) % 2 == 0) {
                for (int i = 0; i < PAGE; ++i) data[off + i] = value;
            } else {
                for (int word = 0; word < 24; ++word)
                    for (int byte = 0; byte < 8; ++byte)
                        data[off + word * 128 + byte] = 1 + ((value - 1 + word + byte) % 251);
            }
        }
        if (syscall(SYS_MADVISE, (long)data + begin, CHUNK_SIZE, MADV_PAGEOUT, 0, 0, 0) != 0)
            fail("FANOUT_FAIL cold pageout\n");
    }
}

static __attribute__((noreturn)) void worker(
    volatile unsigned char *hot, volatile unsigned char *cold, int ready, int resume, unsigned char id
) {
    volatile unsigned char *tail = cold + COLD_SIZE - PAGE;
    unsigned char ok = hot[0] == 37 && hot[HOT_SIZE - PAGE] == 37 &&
                       cold[0] == pattern(0) && *tail == pattern(COLD_SIZE / PAGE - 1);
    if (ok) {
        /* Every sibling modifies the same four virtual pages. */
        hot[0] = id;
        hot[HOT_SIZE - PAGE] = id;
        cold[0] = id;
        *tail = id;
    }
    if (syscall(SYS_WRITE, ready, (long)&ok, 1, 0, 0, 0) != 1 || !ok)
        quit(2);
    unsigned char go;
    if (syscall(SYS_READ, resume, (long)&go, 1, 0, 0, 0) != 1 || go != 1)
        quit(3);
    quit(hot[0] == id && hot[HOT_SIZE - PAGE] == id && cold[0] == id && *tail == id ? 0 : 4);
}

void _start(void) {
    const long base = 0x2000000000L;
    volatile unsigned char *hot = (void *)base;
    volatile unsigned char *cold = (void *)(base + HOT_SIZE);
    if (syscall(SYS_MMAP, base, HOT_SIZE + COLD_SIZE, PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0) != base)
        fail("FANOUT_FAIL mapping workspace\n");
    for (long off = 0; off < HOT_SIZE; off += PAGE) hot[off] = 37;
    fill_cold(cold);

    int ready[2], resume[2];
    if (syscall(SYS_PIPE2, (long)ready, 0, 0, 0, 0, 0) != 0 ||
        syscall(SYS_PIPE2, (long)resume, 0, 0, 0, 0, 0) != 0)
        fail("FANOUT_FAIL creating barriers\n");

    metric("FANOUT_BASE_HEAP_KIB ", heap_used_kib());
    unsigned long start = usec();
    int count = 0;
    for (; count < FANOUT_CHILDREN; ++count) {
        long child = syscall(SYS_CLONE, SIGCHLD, 0, 0, 0, 0, 0);
        if (child == 0) worker(hot, cold, ready[1], resume[0], (unsigned char)(64 + count));
        if (child < 0) {
            metric("FANOUT_CLONE_ERRNO ", -child);
            break;
        }
        unsigned char ok;
        if (syscall(SYS_READ, ready[0], (long)&ok, 1, 0, 0, 0) != 1 || !ok)
            fail("FANOUT_FAIL child readiness or inherited data\n");
        metric("FANOUT_READY ", count + 1);
        if ((count + 1) % 8 == 0) metric("FANOUT_HEAP_KIB ", heap_used_kib());
    }

    unsigned long ready_us = usec() - start;
    metric("FANOUT_LIVE ", count);
    metric("FANOUT_READY_US ", ready_us);
    metric("FANOUT_LIVE_HEAP_KIB ", heap_used_kib());
    if (hot[0] != 37 || hot[HOT_SIZE - PAGE] != 37 ||
        cold[0] != pattern(0) || cold[COLD_SIZE - PAGE] != pattern(COLD_SIZE / PAGE - 1))
        fail("FANOUT_FAIL children changed the parent\n");

    unsigned char release[FANOUT_CHILDREN];
    for (int i = 0; i < count; ++i) release[i] = 1;
    if (syscall(SYS_WRITE, resume[1], (long)release, count, 0, 0, 0) != count)
        fail("FANOUT_FAIL releasing children\n");
    for (int i = 0; i < count; ++i) {
        int status = -1;
        if (syscall(SYS_WAIT4, -1, (long)&status, 0, 0, 0, 0) <= 0 || status)
            fail("FANOUT_FAIL sibling isolation or reaping\n");
    }
    if (count != FANOUT_CHILDREN) fail("FANOUT_FAIL incomplete cohort\n");
    print("FANOUT_PASS\n");
    quit(0);
}
