/* Freestanding RV64 positioned-vector I/O regression. */
enum {
    SYS_DUP = 23, SYS_OPENAT = 56, SYS_CLOSE = 57, SYS_PIPE2 = 59, SYS_LSEEK = 62,
    SYS_READ = 63, SYS_WRITE = 64, SYS_PREADV = 69, SYS_PWRITEV = 70, SYS_EXIT = 93,
    SYS_SOCKET = 198, SYS_MUNMAP = 215, SYS_MMAP = 222, SYS_MPROTECT = 226,
    AT_FDCWD = -100, O_RDONLY = 0, O_WRONLY = 1, O_RDWR = 2, O_CREAT = 64,
    O_TRUNC = 512, O_APPEND = 1024, SEEK_SET = 0, SEEK_CUR = 1,
    PROT_NONE = 0, PROT_READ = 1, PROT_WRITE = 2, MAP_PRIVATE = 2, MAP_ANONYMOUS = 32,
    EBADF = 9, EFAULT = 14, EINVAL = 22, ESPIPE = 29, ENOSYS = 38,
};

struct iovec { void *base; unsigned long length; };

static long syscall(long nr, long a, long b, long c, long d, long e, long f)
{
    register long a0 asm("a0") = a, a1 asm("a1") = b, a2 asm("a2") = c;
    register long a3 asm("a3") = d, a4 asm("a4") = e, a5 asm("a5") = f;
    register long a7 asm("a7") = nr;
    asm volatile ("ecall" : "+r"(a0)
        : "r"(a1), "r"(a2), "r"(a3), "r"(a4), "r"(a5), "r"(a7) : "memory");
    return a0;
}

static void print(const char *message)
{
    unsigned long length = 0;
    while (message[length]) length++;
    syscall(SYS_WRITE, 1, (long)message, length, 0, 0, 0);
}

static void finish(int code)
{
    syscall(SYS_EXIT, code, 0, 0, 0, 0, 0);
    __builtin_unreachable();
}

static void check(int success, const char *error)
{
    if (success) return;
    print("ALVENX_POSIOV_FAIL\n");
    print(error);
    finish(1);
}

static long open(int flags)
{
    return syscall(SYS_OPENAT, AT_FDCWD, (long)"/glibc/positioned-iov-probe.txt", flags, 0600, 0, 0);
}

static long seek(long fd, long offset, int mode)
{
    return syscall(SYS_LSEEK, fd, offset, mode, 0, 0, 0);
}

static long vector(long nr, long fd, struct iovec *vec, long count, long offset)
{
    return syscall(nr, fd, (long)vec, count, offset, (unsigned long)offset >> 32, 0);
}

void _start(void)
{
    long fd = open(O_CREAT | O_TRUNC | O_RDWR);
    check(fd >= 0, "create ordinary file\n");
    const char digits[] = "0123456789";
    check(syscall(SYS_WRITE, fd, (long)digits, 10, 0, 0, 0) == 10, "initial data\n");
    check(seek(fd, 2, SEEK_SET) == 2, "set ordinary cursor\n");
    long alias = syscall(SYS_DUP, fd, 0, 0, 0, 0, 0);
    check(alias >= 0 && seek(alias, 0, SEEK_CUR) == 2, "alias cursor\n");

    char a[] = {'A', 'B'}, b[] = {'C', 'D'};
    struct iovec wz[] = {{a, 2}, {0, 0}, {b, 2}};
    long written = vector(SYS_PWRITEV, alias, wz, 3, 3);
    if (written == -ENOSYS) print("ALVENX_POSIOV_BASELINE_ENOSYS\n");
    check(written == 4, "gather positioned data\n");

    char first[] = {'_', '_'}, second[] = {'_', '_', '_', '_'};
    struct iovec rz[] = {{first, 2}, {0, 0}, {second, 4}};
    check(vector(SYS_PREADV, fd, rz, 3, 2) == 6, "scatter positioned data\n");
    check(first[0] == '2' && first[1] == 'A' && second[0] == 'B'
          && second[1] == 'C' && second[2] == 'D' && second[3] == '7',
          "vector layout and byte positions\n");
    check(seek(fd, 0, SEEK_CUR) == 2 && seek(alias, 0, SEEK_CUR) == 2,
          "positioned syscalls preserve alias cursor\n");
    char ordinary;
    check(syscall(SYS_READ, fd, (long)&ordinary, 1, 0, 0, 0) == 1 && ordinary == '2'
          && seek(alias, 0, SEEK_CUR) == 3, "ordinary read still uses shared cursor\n");
    print("ALVENX_POSIOV_PASS GATHER_SCATTER_AND_ALIAS_CURSOR\n");

    char short_first = '_', short_tail[] = {'_', '_', '_'};
    struct iovec short_vec[] = {{&short_first, 1}, {short_tail, 3}};
    check(vector(SYS_PREADV, fd, short_vec, 2, 8) == 2
          && short_first == '8' && short_tail[0] == '9'
          && short_tail[1] == '_' && short_tail[2] == '_', "short read across vectors\n");
    check(vector(SYS_PREADV, fd, short_vec, 2, 10) == 0
          && short_tail[1] == '_', "clean EOF\n");
    check(vector(SYS_PREADV, fd, short_vec, 2, 0x100000002L) == 0,
          "offset above 32 bits is not truncated\n");
    check(syscall(SYS_PREADV, fd, (long)short_vec, 2, 8, 493, 0) == 2,
          "native RV64 offset register\n");
    print("ALVENX_POSIOV_PASS SHORT_EOF_AND_WIDE_OFFSET\n");

    long mapping = syscall(SYS_MMAP, 0, 8192, PROT_READ | PROT_WRITE,
                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    check(mapping > 0, "test memory mapping\n");
    check(syscall(SYS_MPROTECT, mapping + 4096, 4096, PROT_NONE, 0, 0, 0) == 0,
          "protect next page\n");
    char *last = (void *)(mapping + 4094);
    struct iovec spanning = {last, 4};
    check(vector(SYS_PREADV, fd, &spanning, 1, 0) == 2 && last[0] == '0' && last[1] == '1',
          "read returns prefix before inaccessible page\n");
    last[0] = 'L';
    last[1] = 'R';
    check(vector(SYS_PWRITEV, fd, &spanning, 1, 4) == 2,
          "write returns the copied prefix\n");
    check(vector(SYS_PREADV, fd, &spanning, 1, 4) == 2 && last[0] == 'L' && last[1] == 'R',
          "written prefix is readable\n");
    struct iovec inaccessible = {(void *)(mapping + 4096), 2};
    check(vector(SYS_PREADV, fd, &inaccessible, 1, 0) == -EFAULT
          && vector(SYS_PWRITEV, fd, &inaccessible, 1, 0) == -EFAULT,
          "first inaccessible buffer fails without progress\n");
    check(syscall(SYS_MUNMAP, mapping, 8192, 0, 0, 0, 0) == 0, "clear test mapping\n");
    print("ALVENX_POSIOV_PASS PAGE_FAULT_SHORT_TRANSFER\n");

    long append = open(O_RDWR | O_APPEND);
    check(append >= 0 && seek(append, 1, SEEK_SET) == 1, "open append file\n");
    check(vector(SYS_PWRITEV, append, wz, 3, 1) == 4 && seek(append, 0, SEEK_CUR) == 1,
          "O_APPEND works without advancing the cursor\n");
    check(vector(SYS_PREADV, fd, rz, 3, 10) == 4
          && first[0] == 'A' && first[1] == 'B' && second[0] == 'C' && second[1] == 'D',
          "appended data at former EOF\n");
    print("ALVENX_POSIOV_PASS APPEND_POLICY\n");

    long readonly = open(O_RDONLY), writeonly = open(O_WRONLY);
    int pipe[2];
    check(readonly >= 0 && writeonly >= 0
          && syscall(SYS_PIPE2, (long)pipe, 0, 0, 0, 0, 0) == 0, "error test descriptors\n");
    long sock = syscall(SYS_SOCKET, 2, 2, 0, 0, 0, 0);
    struct iovec invalid_len = {first, (unsigned long)-1};
    check(sock >= 0 && vector(SYS_PREADV, sock, rz, 3, 0) == -ESPIPE
          && vector(SYS_PWRITEV, sock, wz, 3, 0) == -ESPIPE, "socket is not seekable\n");
    check(vector(SYS_PREADV, pipe[0], rz, 3, 0) == -ESPIPE
          && vector(SYS_PWRITEV, pipe[1], wz, 3, 0) == -ESPIPE, "pipe is not seekable\n");
    check(vector(SYS_PREADV, writeonly, rz, 3, 0) == -EBADF
          && vector(SYS_PWRITEV, readonly, wz, 3, 0) == -EBADF
          && vector(SYS_PREADV, -1, 0, 0, 0) == -EBADF, "descriptor errors\n");
    check(vector(SYS_PREADV, fd, rz, 3, -1) == -EINVAL
          && vector(SYS_PWRITEV, fd, wz, 3, 0x7fffffffffffffffL) == -EINVAL
          && vector(SYS_PREADV, fd, &invalid_len, 1, 0) == -EINVAL
          && vector(SYS_PREADV, fd, rz, 1025, 0) == -EINVAL,
          "invalid offsets, lengths and vector counts\n");
    check(vector(SYS_PREADV, fd, 0, 1, 0) == -EFAULT
          && vector(SYS_PREADV, fd, 0, 0, 0) == 0, "null vector metadata handling\n");
    print("ALVENX_POSIOV_PASS ERRORS\n");
    print("ALVENX_POSIOV_OK\n");
    finish(0);
}
