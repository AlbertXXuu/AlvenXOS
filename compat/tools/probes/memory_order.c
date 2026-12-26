/* Freestanding Linux memory-ordering syscall ABI probe. */
enum {
    SYS_WRITE = 64, SYS_EXIT = 93, SYS_CLONE = 220, SYS_WAIT4 = 260,
    SYS_MEMBARRIER = 283, SYS_RSEQ = 293, SYS_RISCV_FLUSH_ICACHE = 259,
    SIGCHLD = 17, EPERM = 1, EINVAL = 22, ENOSYS = 38,
    GLOBAL = 1, GLOBAL_EXPEDITED = 2, REGISTER_GLOBAL_EXPEDITED = 4,
    PRIVATE_EXPEDITED = 8, REGISTER_PRIVATE_EXPEDITED = 16,
    GET_REGISTRATIONS = 512,
};

#if defined(__loongarch__)
#define REGISTER(name) "$" #name
#else
#define REGISTER(name) #name
#endif

static long call(long number, long arg0, long arg1, long arg2, long arg3,
                 long arg4)
{
    register long a0 asm(REGISTER(a0)) = arg0;
    register long a1 asm(REGISTER(a1)) = arg1;
    register long a2 asm(REGISTER(a2)) = arg2;
    register long a3 asm(REGISTER(a3)) = arg3;
    register long a4 asm(REGISTER(a4)) = arg4;
    register long a7 asm(REGISTER(a7)) = number;
#if defined(__riscv)
    asm volatile("ecall" : "+r"(a0) : "r"(a1), "r"(a2), "r"(a3),
                 "r"(a4), "r"(a7) : "memory");
#elif defined(__loongarch__)
    asm volatile("syscall 0" : "+r"(a0) : "r"(a1), "r"(a2), "r"(a3),
                 "r"(a4), "r"(a7) : "memory");
#else
#error Unsupported architecture
#endif
    return a0;
}

static long barrier(long command, long flags)
{
    return call(SYS_MEMBARRIER, command, flags, 0, 0, 0);
}

static __attribute__((noreturn)) void finish(int status)
{
    call(SYS_EXIT, status, 0, 0, 0, 0);
    __builtin_trap();
}

void _start(void)
{
    const long required = GLOBAL | GLOBAL_EXPEDITED | REGISTER_GLOBAL_EXPEDITED |
        PRIVATE_EXPEDITED | REGISTER_PRIVATE_EXPEDITED | GET_REGISTRATIONS;
    const long query = barrier(0, 0);
    if ((query & required) != required || barrier(0, 1) != -EINVAL)
        finish(11);
    if (barrier(GLOBAL, 0) || barrier(GLOBAL_EXPEDITED, 0) ||
        barrier(PRIVATE_EXPEDITED, 0) != -EPERM || barrier(1L << 20, 0) != -EINVAL)
        finish(12);
    if (barrier(REGISTER_GLOBAL_EXPEDITED, 0) ||
        barrier(REGISTER_PRIVATE_EXPEDITED, 0) || barrier(PRIVATE_EXPEDITED, 0) ||
        barrier(GET_REGISTRATIONS, 0) != (REGISTER_GLOBAL_EXPEDITED | REGISTER_PRIVATE_EXPEDITED))
        finish(13);

    const long child = call(SYS_CLONE, SIGCHLD, 0, 0, 0, 0);
    if (child < 0)
        finish(14);
    if (child == 0)
        finish(barrier(PRIVATE_EXPEDITED, 0) != 0);
    int status = -1;
    if (call(SYS_WAIT4, child, (long)&status, 0, 0, 0) != child || status != 0)
        finish(15);

    if (call(SYS_RSEQ, 0, 0, 0, 0, 0) != -ENOSYS)
        finish(16);
#if defined(__riscv)
    if (call(SYS_RISCV_FLUSH_ICACHE, 0, 0, 2, 0, 0) != -EINVAL ||
        call(SYS_RISCV_FLUSH_ICACHE, 0, 0, 1, 0, 0) ||
        call(SYS_RISCV_FLUSH_ICACHE, 0, 0, 0, 0, 0))
        finish(17);
#endif
    const char message[] = "MEMORY_ORDER_ABI_PASS\n";
    call(SYS_WRITE, 1, (long)message, sizeof(message) - 1, 0, 0);
    finish(0);
}
