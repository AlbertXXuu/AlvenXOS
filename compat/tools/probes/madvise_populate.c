/* Check page residency and Linux errno results for existing mappings. */
enum {
    SYS_WRITE = 64, SYS_EXIT = 93, SYS_MUNMAP = 215, SYS_MMAP = 222,
    SYS_MPROTECT = 226, SYS_MINCORE = 232, SYS_MADVISE = 233,
    PROT_NONE = 0, PROT_READ = 1, PROT_WRITE = 2,
    MAP_PRIVATE_ANON = 0x22, POPULATE_READ = 22, POPULATE_WRITE = 23,
    ENOMEM = 12, EINVAL = 22, PAGE = 4096,
};

#if defined(__loongarch__)
#define REGISTER(name) "$" #name
#define SYSCALL "syscall 0"
#elif defined(__riscv)
#define REGISTER(name) #name
#define SYSCALL "ecall"
#else
#error Unsupported architecture
#endif

static long call(long number, long arg0, long arg1, long arg2, long arg3,
                 long arg4, long arg5)
{
    register long a0 asm(REGISTER(a0)) = arg0;
    register long a1 asm(REGISTER(a1)) = arg1;
    register long a2 asm(REGISTER(a2)) = arg2;
    register long a3 asm(REGISTER(a3)) = arg3;
    register long a4 asm(REGISTER(a4)) = arg4;
    register long a5 asm(REGISTER(a5)) = arg5;
    register long a7 asm(REGISTER(a7)) = number;
    asm volatile(SYSCALL : "+r"(a0) : "r"(a1), "r"(a2), "r"(a3),
                 "r"(a4), "r"(a5), "r"(a7) : "memory");
    return a0;
}

static __attribute__((noreturn)) void finish(int status)
{
    call(SYS_EXIT, status, 0, 0, 0, 0, 0);
    __builtin_trap();
}

static long advise(long start, long length, int advice)
{
    return call(SYS_MADVISE, start, length, advice, 0, 0, 0);
}

static unsigned int residency(long start)
{
    unsigned char pages[3];
    if (call(SYS_MINCORE, start, 3 * PAGE, (long)pages, 0, 0, 0))
        finish(11);
    return (pages[0] & 1) | ((pages[1] & 1) << 1) | ((pages[2] & 1) << 2);
}

void _start(void)
{
    long mapping = call(SYS_MMAP, 0, 3 * PAGE, PROT_READ | PROT_WRITE,
                        MAP_PRIVATE_ANON, -1, 0);
    if (mapping < 0 || residency(mapping) != 0)
        finish(10);
    if (advise(mapping + PAGE, 1, POPULATE_READ) || residency(mapping) != 2)
        finish(21);
    if (advise(mapping, 3 * PAGE, POPULATE_WRITE) || residency(mapping) != 7)
        finish(22);

    volatile unsigned char *data = (void *)mapping;
    if (data[0] || data[PAGE] || data[2 * PAGE])
        finish(23);
    data[0] = 1;
    data[PAGE] = 2;
    data[2 * PAGE] = 3;
    if (advise(mapping, 3 * PAGE, POPULATE_READ) ||
        data[0] != 1 || data[PAGE] != 2 || data[2 * PAGE] != 3)
        finish(24);

    if (call(SYS_MPROTECT, mapping + PAGE, PAGE, PROT_READ, 0, 0, 0) ||
        advise(mapping + PAGE, PAGE, POPULATE_WRITE) != -EINVAL ||
        advise(mapping + PAGE, PAGE, POPULATE_READ))
        finish(25);
    if (call(SYS_MPROTECT, mapping + PAGE, PAGE, PROT_NONE, 0, 0, 0) ||
        advise(mapping + PAGE, PAGE, POPULATE_READ) != -EINVAL)
        finish(26);
    if (call(SYS_MUNMAP, mapping + PAGE, PAGE, 0, 0, 0, 0) ||
        advise(mapping, 3 * PAGE, POPULATE_READ) != -ENOMEM)
        finish(27);
    if (advise(0, 0, POPULATE_READ) || advise(0, 0, POPULATE_WRITE) ||
        advise(0, 0, 999) != -EINVAL || advise(mapping + 1, PAGE, POPULATE_READ) != -EINVAL)
        finish(28);
    if (call(SYS_MUNMAP, mapping, 3 * PAGE, 0, 0, 0, 0))
        finish(29);

    const char message[] = "MADVISE_POPULATE_PASS\n";
    call(SYS_WRITE, 1, (long)message, sizeof(message) - 1, 0, 0, 0);
    finish(0);
}
