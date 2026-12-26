/* RV64 userspace regression probe for virtual memory mappings. */
enum {
    PAGE = 4096,
    PROT_NONE = 0, PROT_READ = 1, PROT_WRITE = 2,
    MAP_PRIVATE = 2, MAP_FIXED = 0x10, MAP_ANONYMOUS = 0x20,
    MAP_FIXED_NOREPLACE = 0x100000,
    SYS_OPENAT = 56, SYS_CLOSE = 57, SYS_READ = 63, SYS_WRITE = 64, SYS_EXIT = 93,
    SYS_BRK = 214, SYS_MUNMAP = 215,
    SYS_CLONE = 220, SYS_MMAP = 222, SYS_MPROTECT = 226, SYS_WAIT4 = 260,
    EBADF = 9, ENOMEM = 12, EFAULT = 14, EEXIST = 17, EINVAL = 22, SIGSEGV = 11, SIGCHLD = 17,
};

static long call(long number, long a, long b, long c, long d, long e, long f) {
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

static void print(const char *s) {
    long length = 0;
    while (s[length]) ++length;
    call(SYS_WRITE, 1, (long)s, length, 0, 0, 0);
}

static int failures;

static void expect(int ok, const char *failure) {
    if (!ok) {
        ++failures;
        print(failure);
    }
}

static __attribute__((noreturn)) void quit(int code) {
    call(SYS_EXIT, code, 0, 0, 0, 0, 0);
    for (;;) asm volatile("unimp");
}

static long alloc(long pages, int prot) {
    long addr = call(SYS_MMAP, 0, pages * PAGE, prot, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (addr < 0) {
        print("MMAP_FAIL allocation\n");
        quit(1);
    }
    return addr;
}

static long protect(long addr, long len, int prot) {
    return call(SYS_MPROTECT, addr, len, prot, 0, 0, 0);
}

static long unmap(long addr, long len) {
    return call(SYS_MUNMAP, addr, len, 0, 0, 0, 0);
}

static int wait_status(long child) {
    int status = 0;
    if (child <= 0 || call(SYS_WAIT4, child, (long)&status, 0, 0, 0, 0) != child)
        return -1;
    return status;
}

static void expect_read_fault(long addr, const char *failure) {
    long child = call(SYS_CLONE, SIGCHLD, 0, 0, 0, 0, 0);
    if (child == 0) {
        unsigned char value = *(volatile unsigned char *)addr;
        quit(value == 0 ? 0 : 2);
    }
    expect((wait_status(child) & 0x7f) == SIGSEGV, failure);
}

static long set_break(long addr) {
    return call(SYS_BRK, addr, 0, 0, 0, 0, 0);
}

static void check_heap(void) {
    long base = set_break(0);
    long page = (base + PAGE - 1) & -PAGE;
    long tail = page + PAGE;
    if (set_break(tail + PAGE) != tail + PAGE) {
        expect(0, "MMAP_FAIL growing heap\n");
        return;
    }
    volatile unsigned char *first = (void *)page;
    volatile unsigned char *second = (void *)tail;
    *first = 16;
    *second = 17;
    expect(set_break(page + 1) == page + 1 && *first == 16,
           "MMAP_FAIL shrinking heap lost the retained partial page\n");
    expect_read_fault(tail, "MMAP_FAIL released heap page was readable\n");
    expect(set_break(base) == base && set_break(base - 1) == base,
           "MMAP_FAIL brk moved below the heap base\n");

    long fixed = call(SYS_MMAP, tail, PAGE, PROT_READ,
                      MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    expect(fixed == tail, "MMAP_FAIL mapping at released heap address\n");
    if (fixed == tail) {
        expect(set_break(tail + PAGE) == base,
               "MMAP_FAIL growing heap replaced a separate mapping\n");
        unmap(tail, PAGE);
    }
}

static void check_fork_mapping(long addr) {
    long mapped = call(SYS_MMAP, addr, PAGE, PROT_WRITE,
                       MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    expect(mapped == addr, "MMAP_FAIL mapping at a fixed address for fork\n");
    if (mapped != addr) return;
    volatile unsigned char *value = (void *)addr;
    *value = 40;
    long child = call(SYS_CLONE, SIGCHLD, 0, 0, 0, 0, 0);
    if (child == 0) {
        if (*value != 40) quit(5);
        *value = 55;
        quit(0);
    }
    expect(wait_status(child) == 0 && *value == 40,
           "MMAP_FAIL fixed mapping was not inherited privately\n");
    expect(unmap(addr, PAGE) == 0, "MMAP_FAIL unmapping a fixed address after fork\n");
}

void _start(void) {
    int rw = PROT_READ | PROT_WRITE;
    long addr = alloc(2, rw);
    volatile unsigned char *data = (void *)addr;
    data[0] = 42;
    data[PAGE] = 71;
    expect(call(SYS_MMAP, addr, PAGE, rw, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0)
               == -EEXIST && data[0] == 42,
           "MMAP_FAIL fixed-noreplace collision\n");
    expect(call(SYS_MMAP, addr, PAGE, rw, MAP_PRIVATE | MAP_FIXED, -1, 0)
               == -EBADF && data[0] == 42,
           "MMAP_FAIL invalid fixed file mapping changed existing data\n");
    if (protect(addr + 1, PAGE, PROT_READ) != -EINVAL) {
        expect(0, "MMAP_FAIL unaligned mprotect\n");
        protect(addr, PAGE, rw);
    }
    expect(unmap(addr + 1, PAGE) == -EINVAL, "MMAP_FAIL unaligned munmap\n");
    expect(unmap(addr + PAGE, 0) == -EINVAL, "MMAP_FAIL zero-length munmap\n");
    expect(data[PAGE] == 71, "MMAP_FAIL adjacent page changed\n");
    expect(unmap(addr, 2 * PAGE) == 0, "MMAP_FAIL release range\n");
    long again = call(SYS_MMAP, addr, 2 * PAGE, rw,
                      MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0);
    expect(again == addr, "MMAP_FAIL exact free address not honored\n");
    if (again == addr) expect(data[0] == 0, "MMAP_FAIL remapped page was not zeroed\n");

    long split = alloc(3, rw);
    expect(call(SYS_MMAP, split, PAGE, rw, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE, -1, 0)
               == -EEXIST,
           "MMAP_FAIL fixed-noreplace ignored a lazy mapping\n");
    expect(unmap(split + PAGE, PAGE) == 0, "MMAP_FAIL unmap middle page\n");
    expect(protect(split, 3 * PAGE, PROT_READ) == -ENOMEM, "MMAP_FAIL mprotect crossed a hole\n");

    long lazy = alloc(1, PROT_NONE);
    expect(protect(lazy, PAGE, rw) == 0, "MMAP_FAIL enabling untouched page\n");
    volatile unsigned char *guarded = (void *)lazy;
    expect(*guarded == 0, "MMAP_FAIL first touch did not zero the page\n");
    *guarded = 19;
    expect(protect(lazy, PAGE, PROT_NONE) == 0, "MMAP_FAIL protecting present page\n");
    expect(call(SYS_WRITE, 1, lazy, 1, 0, 0, 0) == -EFAULT,
           "MMAP_FAIL write syscall read a PROT_NONE buffer\n");
    expect_read_fault(lazy, "MMAP_FAIL present PROT_NONE page was readable after fork\n");
    expect(protect(lazy, PAGE, rw) == 0 && *guarded == 19, "MMAP_FAIL protection lost page data\n");

    long inaccessible = alloc(1, PROT_NONE);
    expect_read_fault(inaccessible, "MMAP_FAIL untouched PROT_NONE page was readable after fork\n");

    long ro = alloc(1, rw);
    volatile unsigned char *private = (void *)ro;
    *private = 25;
    expect(protect(ro, PAGE, PROT_READ) == 0, "MMAP_FAIL making page read-only\n");
    long child = call(SYS_CLONE, SIGCHLD, 0, 0, 0, 0, 0);
    if (child == 0) {
        if (protect(ro, PAGE, PROT_WRITE) != 0) quit(3);
        *private = 93;
        quit(0);
    }
    expect(wait_status(child) == 0 && *private == 25,
           "MMAP_FAIL child mprotect enabled writes to a shared frame\n");

    long fd = call(SYS_OPENAT, -100, (long)"/glibc/basic/brk", 0, 0, 0, 0);
    expect(fd >= 0, "MMAP_FAIL opening file to map\n");
    if (fd >= 0) {
        long buf = alloc(1, rw);
        expect(call(SYS_READ, fd, buf, 1, 0, 0, 0) == 1
                   && *(volatile unsigned char *)buf == 0x7f,
               "MMAP_FAIL read syscall failed to populate an untouched buffer\n");
        expect(unmap(buf, PAGE) == 0, "MMAP_FAIL releasing a read buffer\n");
        long addr = call(SYS_MMAP, 0, PAGE, PROT_NONE, MAP_PRIVATE, fd, 0);
        expect(addr >= 0, "MMAP_FAIL mapping a file as PROT_NONE\n");
        if (addr >= 0) {
            expect_read_fault(addr, "MMAP_FAIL PROT_NONE file mapping was readable\n");
            expect(protect(addr, PAGE, PROT_READ) == 0
                       && *(volatile unsigned char *)addr == 0x7f,
                   "MMAP_FAIL file mapping did not retain ELF data\n");
            expect(unmap(addr, PAGE) == 0, "MMAP_FAIL unmapping an open file mapping\n");
        }
        call(SYS_CLOSE, fd, 0, 0, 0, 0, 0);
    }
    check_heap();
    check_fork_mapping(PAGE);
    check_fork_mapping(0x500000000);
    if (failures == 0) print("MMAP_BOUNDARIES_PASS\n");
    quit(failures != 0);
}
