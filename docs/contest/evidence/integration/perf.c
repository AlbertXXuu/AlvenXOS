#define _GNU_SOURCE
#include <dirent.h>
#include <err.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum { CHUNK = 4096, STRIDE = 32768, FILE_SIZE = 12 * 1024 * 1024 };

static void check(int valid, const char *label)
{
    if (!valid)
        errx(1, "%s (errno=%d)", label, errno);
}

static uint64_t now_ns(void)
{
    struct timespec ts;
    check(clock_gettime(CLOCK_MONOTONIC, &ts) == 0, "clock_gettime");
    return (uint64_t)ts.tv_sec * 1000000000 + ts.tv_nsec;
}

static unsigned char expected(off_t offset)
{
    return offset % STRIDE < CHUNK ? (1 + ((offset / STRIDE) % 251)) : 0;
}

static void probe_read(int fd, off_t offset, size_t count)
{
    unsigned char buf[CHUNK * 2];
    size_t expected_count = offset >= FILE_SIZE ? 0 :
        count < FILE_SIZE - offset ? count : FILE_SIZE - offset;
    ssize_t len = pread(fd, buf, count, offset);
    check(len == expected_count, "pread length");
    for (ssize_t i = 0; i < len; i++)
        if (buf[i] != expected(offset + i))
            errx(1, "pread offset=%ld byte=%ld got=%u expected=%u",
                 (long)offset, (long)i, buf[i], expected(offset + i));
}

static void profile_read(void)
{
    int fd = open("/range-data", O_RDONLY);
    check(fd >= 0, "open range-data");
    uint64_t start = now_ns();
    for (int i = 0; i < 16; i++)
        probe_read(fd, ((i * 137 + 29) % (FILE_SIZE / STRIDE)) * STRIDE, CHUNK);
    printf("PERF ext4_pread16_ns=%lu\n", (unsigned long)(now_ns() - start));
    probe_read(fd, STRIDE - 512, CHUNK + 1024);
    probe_read(fd, 340 * STRIDE - 512, CHUNK + 1024);
    probe_read(fd, FILE_SIZE - 512, CHUNK);
    probe_read(fd, FILE_SIZE + 8192, CHUNK);
    probe_read(fd, 224 * STRIDE + 2 * CHUNK, CHUNK);
    check(close(fd) == 0, "close range-data");
}

static void profile_fds(void)
{
    int base = open("/dev/null", O_RDONLY);
    check(base >= 0, "open /dev/null");
    enum { FIRST = 63, FDS = 704, LOOPS = 10 };
    uint64_t start = now_ns();
    for (int run = 0; run < LOOPS; run++) {
        for (int i = 0; i < FDS; i++)
            check(fcntl(base, F_DUPFD, FIRST) == FIRST + i, "lowest descriptor");
        for (int i = FDS - 1; i >= 0; i--)
            check(close(FIRST + i) == 0, "close duplicate");
    }
    printf("PERF fd_dup_close7040_ns=%lu\n", (unsigned long)(now_ns() - start));
    int fd = fcntl(base, F_DUPFD_CLOEXEC, 63);
    int next = fcntl(base, F_DUPFD, 63);
    check(fd == 63 && next == 64, "bitmap boundary");
    check(fcntl(fd, F_GETFD) == FD_CLOEXEC, "CLOEXEC on duplicate");
    int sock = socket(AF_INET, SOCK_DGRAM, 0);
    check(sock >= 0, "create socket");
    check(dup2(sock, fd) == fd && fcntl(fd, F_GETFD) == 0, "replace file with socket");
    check(dup2(base, sock) == sock, "replace socket with file");
    pid_t child = fork();
    check(child >= 0, "fork descriptor table");
    if (child == 0) {
        if (close(63) != 0 || fcntl(base, F_DUPFD, 63) != 63)
            _exit(1);
        _exit(0);
    }
    int status = -1;
    check(waitpid(child, &status, 0) == child && status == 0, "child descriptor reuse");
    check(fcntl(base, F_DUPFD, 63) == 65, "parent descriptor independence");
    check(close(63) == 0 && close(64) == 0 && close(65) == 0, "close boundary FDs");
    check(close(sock) == 0 && close(base) == 0, "close sources");
}

static void file(const char *path)
{
    int fd = open(path, O_CREAT | O_EXCL | O_WRONLY, 0600);
    check(fd >= 0 && close(fd) == 0, path);
}

static void profile_dirs(void)
{
    check(mkdir("/perf-zone", 0700) == 0, "mkdir perf-zone");
    check(mkdir("/perf-zone/src", 0700) == 0, "mkdir src");
    check(mkdir("/perf-zone/src-sibling", 0700) == 0, "mkdir src-sibling");
    file("/perf-zone/src/file");
    file("/perf-zone/src-sibling/keep");
    for (int i = 0; i < 1800; i++) {
        char path[80];
        snprintf(path, sizeof(path), "/perf-zone/src-sibling/f%04d", i);
        file(path);
    }
    uint64_t start = now_ns();
    for (int i = 0; i < 60; i++) {
        check(rename("/perf-zone/src", "/perf-zone/dst") == 0, "rename src to dst");
        check(rename("/perf-zone/dst", "/perf-zone/src") == 0, "rename dst to src");
    }
    printf("PERF directory_rename120_ns=%lu\n", (unsigned long)(now_ns() - start));
    check(access("/perf-zone/src/file", F_OK) == 0, "source child moved");
    check(access("/perf-zone/src-sibling/keep", F_OK) == 0, "sibling preserved");
    start = now_ns();
    for (int i = 0; i < 90; i++) {
        DIR *d = opendir("/perf-zone/src");
        check(d != NULL, "opendir src");
        int found = 0;
        struct dirent *de;
        while ((de = readdir(d)) != NULL)
            found += strcmp(de->d_name, "file") == 0;
        check(closedir(d) == 0 && found == 1, "directory listing");
    }
    printf("PERF directory_list90_ns=%lu\n", (unsigned long)(now_ns() - start));
    check(renameat2(AT_FDCWD, "/perf-zone/src", AT_FDCWD,
                    "/perf-zone/src-sibling", RENAME_EXCHANGE) == 0, "exchange subtrees");
    check(access("/perf-zone/src/keep", F_OK) == 0 &&
          access("/perf-zone/src-sibling/file", F_OK) == 0, "exchanged subtree data");
}

int main(void)
{
    setvbuf(stdout, NULL, _IONBF, 0);
    profile_read();
    profile_fds();
    profile_dirs();
    puts("PERF_CHECKS_OK");
    return 0;
}
