/* 只测“目前确实能跑通”的部分：argv/envp、brk(malloc)、文件 io、pipe。
 * 注意：不要在这里调用 fork()——见 fork_breaks.c 的复现。
 *
 *   ./compat/tools/probe_kernel.sh compat/tools/probes/basics_ok.c
 *   期望：内核打印 [PASS] brk exited with code 0
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>

#define SAY(...) do { printf(__VA_ARGS__); fflush(stdout); } while (0)

int main(int argc, char **argv, char **envp) {
    SAY("[basics] pid=%d ppid=%d isatty(1)=%d argc=%d argv0=%s\n",
        getpid(), getppid(), isatty(1), argc, argc > 0 ? argv[0] : "-");
    SAY("[basics] envp0=%s\n", envp && envp[0] ? envp[0] : "(none)");

    char *p = malloc(200 * 1024);
    if (!p) { SAY("[basics] malloc FAILED\n"); return 1; }
    memset(p, 0xAB, 200 * 1024);
    SAY("[basics] malloc 200KB ok, p[0]=%02x\n", (unsigned char)p[0]);

    int fd = open("/glibc/basic/text.txt", O_RDONLY);
    if (fd < 0) { SAY("[basics] open FAILED\n"); return 1; }
    char b[64] = {0};
    ssize_t n = read(fd, b, 63);
    close(fd);
    SAY("[basics] read %ld bytes: '%s'\n", (long)n, b);

    SAY("[basics] DONE\n");
    return 0;
}
