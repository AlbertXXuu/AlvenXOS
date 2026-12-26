/* 复现：只调用 glibc 的 fork()，父/子进程的用户态状态就会被破坏。
 *
 *   ./compat/tools/probe_kernel.sh compat/tools/probes/fork_breaks.c
 *
 * 2026-11 实测结果：
 *   MARK main-entry argc=1 argv0=brk
 *   MARK before-fork
 *   MARK parent-after-fork
 *   MARK child-branch
 *   *** stack smashing detected ***: terminated     <- 父进程 abort（没有 parent-after-wait）
 *   [FAIL] brk exited with code 134
 *
 * 根因线索：compat/oscomp-runner/src/task.rs:100 的 TRAP_CX_BUF 是**全局**缓冲区，
 * 而 wait4 在系统调用内部 yield（syscall.rs 的 waitpid 忙等）。父进程让出 CPU 期间，
 * 子进程发生 ecall 会把 TRAP_CX_BUF 覆盖成子进程的寄存器；父进程恢复后
 * trap_handler 把这份“别人的 TrapContext”写回父进程的 trap 页，
 * 于是父进程带着子进程的 tp/sp/pc 继续跑 -> canary 不匹配 / SIGSEGV / SIGILL。
 */
#define _GNU_SOURCE
#include <unistd.h>
#include <string.h>
#include <stdio.h>
#include <sys/wait.h>

static void raw(const char *s) { ssize_t n = write(1, s, strlen(s)); (void)n; }

int main(int argc, char **argv) {
    char b[96];
    int n = snprintf(b, sizeof b, "MARK main-entry argc=%d argv0=%s\n", argc, argc > 0 ? argv[0] : "-");
    ssize_t z = write(1, b, (size_t)n); (void)z;

    raw("MARK before-fork\n");
    pid_t p = fork();
    if (p == 0) {
        raw("MARK child-branch\n");
        _exit(3);
    }
    raw("MARK parent-after-fork\n");
    int st = 0;
    pid_t w = waitpid(p, &st, 0);
    n = snprintf(b, sizeof b, "MARK parent-after-wait w=%d st=%d exit=%d\n", (int)w, st, WEXITSTATUS(st));
    z = write(1, b, (size_t)n); (void)z;
    raw("MARK parent-exit\n");
    return 0;
}
