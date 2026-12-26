/* 第一档验证：改动之后，最基础的 fork + wait4 还能不能跑。
 *
 *   ./compat/tools/run_probe_1g.sh compat/tools/probes/min_fork.c
 *
 * 期望（内核打印 [PASS] brk 说明进程以 0 退出）：
 *   MARK start
 *   MARK child
 *   MARK parent p=<pid>
 *   MARK wait4 w=<pid> st=1792 exited=1 code=7
 *   MARK parent-exit
 *   [PASS] brk exited with code 0
 *
 * 三种失败形态：
 *   卡在 MARK parent 之后   -> wait4 的阻塞/唤醒被破坏
 *   child 之后无 parent     -> trap 返回路径写坏了寄存器（TrapContext）
 *   直接 Page fault / panic -> 调度或地址空间
 */
#define _GNU_SOURCE
#include <unistd.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>

static void raw(const char *s) { ssize_t n = write(1, s, strlen(s)); (void)n; }

int main(void) {
    char b[96];
    int n;
    ssize_t z;

    raw("MARK start\n");

    pid_t p = fork();
    if (p < 0) {
        raw("MARK fork-failed\n");
        return 1;
    }
    if (p == 0) {
        raw("MARK child\n");
        _exit(7);
    }

    n = snprintf(b, sizeof b, "MARK parent p=%d\n", (int)p);
    z = write(1, b, (size_t)n); (void)z;

    int st = 0;
    pid_t w = wait4(p, &st, 0, NULL);

    n = snprintf(b, sizeof b,
                 "MARK wait4 w=%d st=%d exited=%d code=%d\n",
                 (int)w, st, WIFEXITED(st),
                 WIFEXITED(st) ? WEXITSTATUS(st) : -1);
    z = write(1, b, (size_t)n); (void)z;

    raw("MARK parent-exit\n");
    return 0;
}
