/* RV64 filesystem synchronization syscall regression probe. */
enum {
    SYS_OPENAT = 56, SYS_PIPE2 = 59, SYS_WRITE = 64,
    SYS_SYNC = 81, SYS_FSYNC = 82, SYS_FDATASYNC = 83, SYS_EXIT = 93,
    SYS_SOCKET = 198, SYS_SYNCFS = 267, AT_FDCWD = -100, O_PATH = 0x200000,
    AF_INET = 2, SOCK_DGRAM = 2, EBADF = 9, EINVAL = 22,
};

static long call(long number, long arg0, long arg1, long arg2)
{
    register long a0 asm("a0") = arg0;
    register long a1 asm("a1") = arg1;
    register long a2 asm("a2") = arg2;
    register long a7 asm("a7") = number;
    asm volatile("ecall" : "+r"(a0) : "r"(a1), "r"(a2), "r"(a7) : "memory");
    return a0;
}

static __attribute__((noreturn)) void finish(int status)
{
    call(SYS_EXIT, status, 0, 0);
    __builtin_trap();
}

void _start(void)
{
    const char path[] = "/glibc/busybox";
    const long file = call(SYS_OPENAT, AT_FDCWD, (long)path, 0);
    if (file < 0 || call(SYS_SYNCFS, file, 0, 0) || call(SYS_SYNCFS, -1, 0, 0) != -EBADF)
        finish(21);
    if (call(SYS_FSYNC, file, 0, 0) || call(SYS_FDATASYNC, file, 0, 0))
        finish(22);

    const long path_fd = call(SYS_OPENAT, AT_FDCWD, (long)path, O_PATH);
    if (path_fd < 0 || call(SYS_SYNCFS, path_fd, 0, 0) != -EBADF ||
        call(SYS_FSYNC, path_fd, 0, 0) != -EBADF)
        finish(23);

    int pipe[2];
    if (call(SYS_PIPE2, (long)pipe, 0, 0) || call(SYS_FSYNC, pipe[0], 0, 0) != -EINVAL ||
        call(SYS_FDATASYNC, pipe[1], 0, 0) != -EINVAL)
        finish(24);
    if (call(SYS_SYNC, 0, 0, 0))
        finish(25);
    const long socket = call(SYS_SOCKET, AF_INET, SOCK_DGRAM, 0);
    if (socket < 0 || call(SYS_SYNCFS, socket, 0, 0) ||
        call(SYS_FSYNC, socket, 0, 0) != -EINVAL)
        finish(26);

    const char message[] = "FILESYSTEM_SYNC_ABI_PASS\n";
    call(SYS_WRITE, 1, (long)message, sizeof(message) - 1);
    finish(0);
}
