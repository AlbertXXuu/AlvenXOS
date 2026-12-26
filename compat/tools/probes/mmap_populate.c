/* Check mmap population before the test program touches the mapping. */
enum {
    SYS_WRITE = 64, SYS_EXIT = 93, SYS_MUNMAP = 215,
    SYS_MMAP = 222, SYS_MINCORE = 232,
    PROT_NONE = 0, PROT_READ = 1, PROT_WRITE = 2,
    MAP_SHARED = 1, MAP_PRIVATE = 2, MAP_ANONYMOUS = 0x20,
    MAP_POPULATE = 0x8000, MAP_NONBLOCK = 0x10000,
    LENGTH = 3 * 4096,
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

static void check_mapping(int prot, int flags, int resident, int status)
{
    long mapping = call(SYS_MMAP, 0, LENGTH, prot, flags | MAP_ANONYMOUS, -1, 0);
    unsigned char pages[3] = {0xff, 0xff, 0xff};
    if (mapping < 0 || call(SYS_MINCORE, mapping, LENGTH, (long)pages, 0, 0, 0))
        finish(status);
    for (unsigned int i = 0; i < sizeof(pages); ++i) {
        if ((pages[i] & 1) != resident)
            finish(status);
    }
    if (call(SYS_MUNMAP, mapping, LENGTH, 0, 0, 0, 0))
        finish(status);
}

void _start(void)
{
    const int writable = PROT_READ | PROT_WRITE;
    check_mapping(writable, MAP_PRIVATE, 0, 10);
    check_mapping(writable, MAP_PRIVATE | MAP_POPULATE, 1, 11);
    check_mapping(writable, MAP_SHARED | MAP_POPULATE, 1, 12);
    check_mapping(PROT_READ, MAP_PRIVATE | MAP_POPULATE, 1, 13);
    check_mapping(writable, MAP_PRIVATE | MAP_POPULATE | MAP_NONBLOCK, 0, 14);
    check_mapping(writable, MAP_SHARED | MAP_POPULATE | MAP_NONBLOCK, 0, 15);
    check_mapping(PROT_NONE, MAP_PRIVATE | MAP_POPULATE, 0, 16);
    const char message[] = "MMAP_POPULATE_PASS\n";
    call(SYS_WRITE, 1, (long)message, sizeof(message) - 1, 0, 0, 0);
    finish(0);
}
