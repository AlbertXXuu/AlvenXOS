#include "raw.h"

enum { PAGE = 4096, PRIVATE_ANON = 0x22, CLONE_VM = 256, SIGCHLD = 17 };
enum { HALF_SIZE = 256 * PAGE, REGION_SIZE = 2 * HALF_SIZE };

static long map(long size)
{
    return sys(222, 0, size, 3, PRIVATE_ANON, -1, 0);
}

static void unmap(long addr, long size)
{
    CHECK(sys(215, addr, size, 0, 0, 0, 0) == 0);
}

static void pipes(int *fds)
{
    CHECK(sys(59, (long)fds, 0, 0, 0, 0, 0) == 0);
}

static void close_fd(int fd)
{
    CHECK(sys(57, fd, 0, 0, 0, 0, 0) == 0);
}

static void wait_exit(long child, int exit_code)
{
    int status = -1;
    CHECK(sys(260, child, (long)&status, 0, 0, 0, 0) == child);
    CHECK(status == (exit_code << 8));
}

static u64 free_memory(void)
{
    u64 buf[14];
    CHECK(sys(179, (long)buf, 0, 0, 0, 0, 0) == 0);
    return buf[5];
}

// This kernel's ru_maxrss slot reports the global byte allocator in KiB.
static u64 kernel_heap_kib(void)
{
    u64 buf[18];
    CHECK(sys(165, 0, (long)buf, 0, 0, 0, 0) == 0);
    return buf[4];
}

static void number(u64 n)
{
    char text[32];
    int start = sizeof(text) - 1;
    text[start] = 0;
    do {
        text[--start] = (char)('0' + n % 10);
        n /= 10;
    } while (n);
    print(&text[start]);
}

extern long spawn(long flags, long stack_top, void (*entry)(void *), void *arg);

asm(".globl spawn\n"
    "spawn:\n"
    "addi a1,a1,-16\n"
    "sd a2,0(a1)\n"
    "sd a3,8(a1)\n"
    "li a2,0\n"
    "li a3,0\n"
    "li a4,0\n"
    "li a7,220\n"
    "ecall\n"
    "bnez a0,1f\n"
    "ld t0,0(sp)\n"
    "ld a0,8(sp)\n"
    "jr t0\n"
    "1: ret\n");

static void child_exit_shared(void *data)
{
    volatile u8 *shared = data;
    CHECK(shared[0] == 17);
    shared[0] = 43;
    finish(23);
}

struct ExecArgs {
    volatile u8 *shared;
    int ready[2];
    int release[2];
};

static void child_exec_shared(void *opaque)
{
    struct ExecArgs *args = opaque;
    CHECK(args->shared[0] == 52);
    args->shared[0] = 68;
    close_fd(args->ready[0]);
    close_fd(args->release[1]);
    CHECK(args->ready[1] < 10 && args->release[0] < 10);
    char ready[] = {(char)('0' + args->ready[1]), 0};
    char release[] = {(char)('0' + args->release[0]), 0};
    char binary[] = "/glibc/ltp/testcases/bin/mm_exec_helper";
    char * argv[] = {binary, ready, release, 0};
    char * envp[] = {0};
    CHECK(sys(221, (long)binary, (long)argv, (long)envp, 0, 0, 0) == 0);
    finish(5);
}

static void shared_lifetime(void)
{
    long memory = map(2 * PAGE);
    long stack = map(8 * PAGE);
    CHECK(memory > 0 && stack > 0);
    volatile u8 *shared = (volatile u8 *)memory;
    shared[0] = 17;
    long child = spawn(CLONE_VM | SIGCHLD, stack + 8 * PAGE, child_exit_shared, (void *)memory);
    CHECK(child > 0);
    wait_exit(child, 23);
    CHECK(shared[0] == 43);
    shared[0] = 52;
    CHECK(shared[0] == 52);
    print("MM_SHARED_CHILD_EXIT_PARENT_READ_WRITE_OK\n");

    struct ExecArgs args = {.shared = shared};
    pipes(args.ready);
    pipes(args.release);
    child = spawn(CLONE_VM | SIGCHLD, stack + 8 * PAGE, child_exec_shared, &args);
    CHECK(child > 0);
    close_fd(args.ready[1]);
    close_fd(args.release[0]);
    char ready = 0;
    CHECK(receive(args.ready[0], &ready, 1) == 1 && ready == 'E');
    CHECK(shared[0] == 68);
    shared[0] = 77;
    shared[PAGE] = 76;
    CHECK(shared[0] == 77 && shared[PAGE] == 76);
    print("MM_SHARED_EXEC_OLD_MM_STILL_READ_WRITE_OK\n");
    CHECK(send(args.release[1], "Q", 1) == 1);
    close_fd(args.ready[0]);
    close_fd(args.release[1]);
    wait_exit(child, 42);
    CHECK(shared[0] == 77 && shared[PAGE] == 76);
    unmap(stack, 8 * PAGE);
    unmap(memory, 2 * PAGE);
}

static unsigned process_count(void)
{
    u64 buf[14];
    CHECK(sys(179, (long)buf, 0, 0, 0, 0, 0) == 0);
    return (unsigned)(buf[10] & 0xffff);
}

struct LastUserArgs {
    volatile u8 *memory;
    int report;
    int release;
};

static void child_last_user(void *opaque)
{
    struct LastUserArgs *args = opaque;
    char ch = 0;
    CHECK(receive(args->release, &ch, 1) == 1 && ch == 'R');
    for (int i = 0; i < HALF_SIZE; i += PAGE)
        CHECK(args->memory[i] == 91);
    args->memory[0] = 115;
    CHECK(args->memory[0] == 115);
    CHECK(send(args->report, "F", 1) == 1);
    CHECK(receive(args->release, &ch, 1) == 1 && ch == 'Q');
    finish(25);
}

static void shared_last_user(void)
{
    int report[2], release[2];
    pipes(report);
    pipes(release);
    u64 before = free_memory();
    unsigned before_count = process_count();
    long creator = sys(220, SIGCHLD, 0, 0, 0, 0, 0);
    CHECK(creator >= 0);
    if (creator == 0) {
        close_fd(report[0]);
        close_fd(release[1]);
        long memory = map(HALF_SIZE);
        long stack = map(8 * PAGE);
        CHECK(memory > 0 && stack > 0);
        struct LastUserArgs args = {
            .memory = (volatile u8 *)memory,
            .report = report[1],
            .release = release[0],
        };
        for (int i = 0; i < HALF_SIZE; i += PAGE) args.memory[i] = 91;
        long last = spawn(CLONE_VM | SIGCHLD, stack + 8 * PAGE, child_last_user, &args);
        CHECK(last > 0);
        finish(24);
    }
    close_fd(report[1]);
    close_fd(release[0]);
    wait_exit(creator, 24);
    CHECK(send(release[1], "R", 1) == 1);
    char ch = 0;
    CHECK(receive(report[0], &ch, 1) == 1 && ch == 'F');
    CHECK(process_count() == before_count + 1);
    u64 live = free_memory();
    CHECK(send(release[1], "Q", 1) == 1);
    close_fd(release[1]);
    CHECK(receive(report[0], &ch, 1) == 0);
    close_fd(report[0]);
    for (int i = 0; i < 500 && process_count() != before_count; ++i)
        sys(124, 0, 0, 0, 0, 0, 0);
    CHECK(process_count() == before_count);
    for (int i = 0; i < 8; ++i) sys(124, 0, 0, 0, 0, 0, 0);
    u64 after = free_memory();
    print("MM_LAST_SHARED_FREE before="); number(before);
    print(" live="); number(live);
    print(" after="); number(after); print("\n");
    CHECK(after >= live + HALF_SIZE / 2);
    CHECK(after + HALF_SIZE / 4 >= before);
    print("MM_LAST_SHARED_OWNER_EXIT_PAGE_RECLAIM_OK\n");
}

static void pagemap(long addr, u64 *entries, int count)
{
    const char path[] = "/proc/self/pagemap";
    long fd = sys(56, -100, (long)path, 0, 0, 0, 0);
    CHECK(fd >= 0);
    long n = count * (long)sizeof(u64);
    long bytes = sys(67, fd, (long)entries, n, (addr / PAGE) * (long)sizeof(u64), 0, 0);
    CHECK(bytes == n);
    close_fd((int)fd);
}

static void child_private_work(long source, long target, int ready, int release)
{
    CHECK(sys(216, source, PAGE, PAGE, 3, target, 0) == target);
    CHECK(*(volatile u8 *)target == 91);
    *(volatile u8 *)target = 102;
    CHECK(*(volatile u8 *)target == 102);

    long from = map(REGION_SIZE);
    long to = map(REGION_SIZE);
    CHECK(from > 0 && to > 0);
    for (long i = 0; i < REGION_SIZE; i += PAGE)
        ((volatile u8 *)from)[i] = 31;
    u64 entries[256];
    pagemap(from, entries, 256);
    for (int i = 0; i < 256; ++i) CHECK(entries[i] == (1UL << 63));
    CHECK(sys(233, from, HALF_SIZE, 21, 0, 0, 0) == 0);
    pagemap(from, entries, 256);
    for (int i = 0; i < 256; ++i) CHECK(entries[i] == (1UL << 62));

    CHECK(sys(216, from, REGION_SIZE, REGION_SIZE, 3, to, 0) == to);
    pagemap(to, entries, 256);
    for (int i = 0; i < 256; ++i) CHECK(entries[i] == (1UL << 62));
    pagemap(to + HALF_SIZE, entries, 256);
    for (int i = 0; i < 256; ++i) CHECK(entries[i] == (1UL << 63));
    CHECK(((volatile u8 *)to)[HALF_SIZE] == 31);
    u8 resident[256];
    CHECK(sys(232, to, HALF_SIZE, (long)resident, 0, 0, 0) == 0);
    for (int i = 0; i < 256; ++i) CHECK(resident[i] == 0);
    pagemap(to, entries, 256);
    CHECK(entries[0] == (1UL << 62));

    // The mapped ranges stay alive while the parent measures allocation.
    // From this point the compressed range is never read or faulted again.
    CHECK(send(ready, "M", 1) == 1);
    char ch = 0;
    CHECK(receive(release, &ch, 1) == 1 && ch == 'Q');
    finish(31);
}

static void retired_private_pages(void)
{
    long source = map(PAGE);
    long target = map(PAGE);
    CHECK(source > 0 && target > 0);
    *(volatile u8 *)source = 91;
    *(volatile u8 *)target = 36;
    for (int iteration = 0; iteration < 4; ++iteration) {
        int ready[2], release[2];
        pipes(ready);
        pipes(release);
        u64 before = free_memory();
        u64 heap_before = kernel_heap_kib();
        long child = sys(220, SIGCHLD, 0, 0, 0, 0, 0);
        CHECK(child >= 0);
        if (child == 0) {
            close_fd(ready[0]);
            close_fd(release[1]);
            child_private_work(source, target, ready[1], release[0]);
        }
        close_fd(ready[1]);
        close_fd(release[0]);
        char ch = 0;
        CHECK(receive(ready[0], &ch, 1) == 1 && ch == 'M');
        u64 live = free_memory();
        u64 heap_live = kernel_heap_kib();
        CHECK(send(release[1], "Q", 1) == 1);
        close_fd(ready[0]);
        close_fd(release[1]);
        wait_exit(child, 31);
        for (int i = 0; i < 8; ++i) sys(124, 0, 0, 0, 0, 0, 0);
        u64 after = free_memory();
        u64 heap_after = kernel_heap_kib();
        print("MM_RETIRE_FREE before="); number(before);
        print(" live="); number(live);
        print(" after="); number(after); print("\n");
        print("MM_RETIRE_HEAP_KIB before="); number(heap_before);
        print(" live="); number(heap_live);
        print(" after="); number(heap_after); print("\n");
        long delay[] = {0, 20000000};
        CHECK(sys(101, (long)delay, 0, 0, 0, 0, 0) == 0);
        print("MM_RETIRE_HEAP_SETTLED_KIB value="); number(kernel_heap_kib()); print("\n");
        CHECK(after >= live + HALF_SIZE / 2);
        CHECK(after + HALF_SIZE / 4 >= before);
        CHECK(*(volatile u8 *)source == 91 && *(volatile u8 *)target == 36);
    }
    print("MM_FIXED_FORK_COMPRESSED_AND_RESIDENT_EXIT_RECLAIM_OK\n");
    unmap(source, PAGE);
    unmap(target, PAGE);
}

void probe_main(void)
{
    shared_lifetime();
    shared_last_user();
    retired_private_pages();
    print("MM_RETIRE_ALL_OK\n");
    finish(0);
}

asm(".globl _start\n"
    "_start:\n"
    "tail probe_main\n");
