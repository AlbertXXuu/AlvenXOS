typedef unsigned long u64;
typedef unsigned char u8;

static inline long sys(long n, long p0, long p1, long p2, long p3, long p4, long p5)
{
    register long a0 asm("a0") = p0;
    register long a1 asm("a1") = p1;
    register long a2 asm("a2") = p2;
    register long a3 asm("a3") = p3;
    register long a4 asm("a4") = p4;
    register long a5 asm("a5") = p5;
    register long a7 asm("a7") = n;
    asm volatile("ecall" : "+r"(a0)
                 : "r"(a1), "r"(a2), "r"(a3), "r"(a4), "r"(a5), "r"(a7)
                 : "memory");
    return a0;
}

static inline long send(int fd, const void *data, long size)
{
    return sys(64, fd, (long)data, size, 0, 0, 0);
}

static inline long receive(int fd, void *data, long size)
{
    return sys(63, fd, (long)data, size, 0, 0, 0);
}

static inline void print(const char *s)
{
    long n = 0;
    while (s[n]) ++n;
    send(1, s, n);
}

static __attribute__((noreturn)) void finish(int status)
{
    sys(93, status, 0, 0, 0, 0, 0);
    for (;;) {}
}

#define CHECK(expr) do { if (!(expr)) { print("MM_RETIRE_FAILURE " #expr "\n"); finish(1); } } while (0)
