/*
 * RV64 scale probe. Build with -nostdlib -static -O2 -fno-builtin
 * -fno-stack-protector -Wl,-Ttext-segment=0x10000. Put the ELF at
 * /glibc/basic/brk in a scratch image and run with 128 or 256 MiB RAM.
 */
enum {
    PAGE = 4096, CHUNK = 64 * 1024 * 1024, CHUNKS = 6,
    PROT_NONE = 0, PROT_READ = 1, PROT_WRITE = 2,
    MAP_PRIVATE = 2, MAP_ANONYMOUS = 0x20, MAP_FIXED_NOREPLACE = 0x100000,
    MADV_PAGEOUT = 21,
    SYS_OPENAT = 56, SYS_CLOSE = 57, SYS_PIPE2 = 59, SYS_READ = 63, SYS_WRITE = 64, SYS_EXIT = 93,
    SYS_MUNMAP = 215, SYS_CLONE = 220, SYS_MMAP = 222, SYS_MPROTECT = 226,
    SYS_MINCORE = 232, SYS_MADVISE = 233, SYS_WAIT4 = 260, SIGCHLD = 17, SIGSEGV = 11,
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

static void pageout(volatile unsigned char *start, long len) {
    if (syscall(SYS_MADVISE, (long)start, len, MADV_PAGEOUT, 0, 0, 0) != 0)
        fail("COMPRESS_FAIL pageout\n");
}

static void protect(volatile unsigned char *start, int prot) {
    if (syscall(SYS_MPROTECT, (long)start, PAGE, prot, 0, 0, 0) != 0)
        fail("COMPRESS_FAIL mprotect\n");
}

static int wait_status(long child) {
    int status = -1;
    if (child <= 0 || syscall(SYS_WAIT4, child, (long)&status, 0, 0, 0, 0) != child)
        fail("COMPRESS_FAIL wait for child\n");
    return status;
}

static unsigned char marker(long page_number) {
    return 1 + (page_number % 251);
}

static unsigned char sparse_byte(unsigned char value, int offset) {
    int word = offset / 128;
    int byte = offset % 128;
    if (word >= 24 || byte >= 8) return 0;
    return 1 + ((value - 1 + word + byte) % 251);
}

static void fill_page(volatile unsigned char *page, long number) {
    unsigned char value = marker(number);
    if (number % 2 == 0) {
        for (int i = 0; i < PAGE; ++i) page[i] = value;
    } else {
        for (int word = 0; word < 24; ++word)
            for (int byte = 0; byte < 8; ++byte)
                page[word * 128 + byte] = sparse_byte(value, word * 128 + byte);
    }
}

static void verify_page(volatile unsigned char *page, long number) {
    unsigned char value = marker(number);
    if (number % 2 == 0) {
        for (int i = 0; i < PAGE; ++i) {
            if (page[i] != value) fail("COMPRESS_FAIL run decode\n");
        }
    } else {
        for (int i = 0; i < PAGE; ++i) {
            if (page[i] != sparse_byte(value, i)) fail("COMPRESS_FAIL sparse decode\n");
        }
    }
}

static long map_private(long addr, long size) {
    return syscall(SYS_MMAP, addr, size, PROT_READ | PROT_WRITE,
                   MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
}

void _start(void) {
    const long base = 0x2000000000L;
    const long size = (long)CHUNK * CHUNKS;
    volatile unsigned char *data = (void *)base;
    if (map_private(base, size) != base) fail("COMPRESS_FAIL reservation\n");

    /* Every page contains nonzero data. Only one chunk is needed at a time. */
    for (long chunk = 0; chunk < CHUNKS; ++chunk) {
        long start = chunk * CHUNK;
        for (long off = start; off < start + CHUNK; off += PAGE)
            fill_page(data + off, off / PAGE);
        pageout(data + start, CHUNK);
        unsigned char resident = 1;
        if (syscall(SYS_MINCORE, base + start, PAGE, (long)&resident, 0, 0, 0) || (resident & 1))
            fail("COMPRESS_FAIL first page stayed resident after pageout\n");
        print("COMPRESS_CHUNK_STORED\n");
    }

    for (long chunk = CHUNKS - 1; chunk >= 0; --chunk) {
        long start = chunk * CHUNK;
        for (long off = start; off < start + CHUNK; off += PAGE)
            verify_page(data + off, off / PAGE);
        pageout(data + start, CHUNK);
    }
    print("COMPRESS_ALL_BYTES_VERIFIED\n");

    protect(data, PROT_NONE);
    long child = syscall(SYS_CLONE, SIGCHLD, 0, 0, 0, 0, 0);
    if (child == 0) quit(*data);
    if ((wait_status(child) & 0x7f) != SIGSEGV)
        fail("COMPRESS_FAIL protected cold page was readable\n");
    protect(data, PROT_READ | PROT_WRITE);

    child = syscall(SYS_CLONE, SIGCHLD, 0, 0, 0, 0, 0);
    if (child == 0) {
        if (data[0] != marker(0) || data[PAGE] != marker(1)) quit(2);
        data[0] = 254;
        data[PAGE] = 253;
        quit(0);
    }
    if (wait_status(child) != 0 || data[0] != marker(0) || data[PAGE] != marker(1))
        fail("COMPRESS_FAIL fork isolation\n");
    pageout(data, 2 * PAGE);

    int pipe_fds[2];
    volatile unsigned char *cross_page = data + PAGE - 2;
    if (syscall(SYS_PIPE2, (long)pipe_fds, 0, 0, 0, 0, 0) != 0 ||
        syscall(SYS_WRITE, pipe_fds[1], (long)"ABCD", 4, 0, 0, 0) != 4 ||
        syscall(SYS_READ, pipe_fds[0], (long)cross_page, 4, 0, 0, 0) != 4 ||
        cross_page[-1] != marker(0) || cross_page[0] != 'A' || cross_page[1] != 'B' ||
        cross_page[2] != 'C' || cross_page[3] != 'D' ||
        cross_page[4] != sparse_byte(marker(1), 2))
        fail("COMPRESS_FAIL cross-page kernel copy\n");
    syscall(SYS_CLOSE, pipe_fds[0], 0, 0, 0, 0, 0);
    syscall(SYS_CLOSE, pipe_fds[1], 0, 0, 0, 0, 0);

    volatile unsigned char *incompressible = data + 2 * PAGE;
    for (int i = 0; i < PAGE; ++i) incompressible[i] = i % 251 + 1;
    pageout(incompressible, PAGE);
    for (int i = 0; i < PAGE; ++i)
        if (incompressible[i] != i % 251 + 1) fail("COMPRESS_FAIL incompressible bytes\n");

    /* openat uses a direct kernel read of this cold, page-aligned string. */
    volatile unsigned char *path = data + 3 * PAGE;
    const char name[] = "/dev/null";
    for (unsigned int i = 0; i < sizeof(name); ++i) path[i] = name[i];
    pageout(path, PAGE);
    long fd = syscall(SYS_OPENAT, -100, (long)path, 0, 0, 0, 0);
    if (fd < 0) fail("COMPRESS_FAIL kernel read from cold page\n");
    syscall(SYS_CLOSE, fd, 0, 0, 0, 0, 0);

    if (syscall(SYS_MUNMAP, (long)path, PAGE, 0, 0, 0, 0) != 0 ||
        map_private((long)path, PAGE) != (long)path || path[0] != 0 ||
        data[4 * PAGE] != marker(4))
        fail("COMPRESS_FAIL partial unmap changed adjacent cold data\n");

    if (syscall(SYS_MUNMAP, base, size, 0, 0, 0, 0) != 0 ||
        map_private(base, 4 * PAGE) != base || data[0] != 0 || data[3 * PAGE] != 0)
        fail("COMPRESS_FAIL stale data after unmap\n");
    print("COMPRESS_PRESSURE_PASS\n");
    quit(0);
}
