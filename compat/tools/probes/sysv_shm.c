/* Freestanding RV64 probe for System V shared-memory lifetime and offsets. */
enum {
    SYS_WRITE = 64, SYS_EXIT = 93, SYS_SHMGET = 194, SYS_SHMCTL = 195,
    SYS_SHMAT = 196, SYS_SHMDT = 197, SYS_BRK = 214, SYS_MUNMAP = 215, SYS_CLONE = 220,
    SYS_EXECVE = 221, SYS_MMAP = 222, SYS_MPROTECT = 226, SYS_WAIT4 = 260,
    IPC_PRIVATE = 0, IPC_CREAT = 01000, IPC_EXCL = 02000,
    IPC_RMID = 0, IPC_SET = 1, IPC_STAT = 2, SHM_RDONLY = 010000,
    SHM_DEST = 01000, SHM_REMAP = 040000, PROT_READ = 1, PROT_WRITE = 2,
    MAP_PRIVATE = 2, MAP_FIXED = 0x10, MAP_ANONYMOUS = 0x20,
    SIGCHLD = 17, ENOENT = 2, EINVAL = 22, EEXIST = 17, EACCES = 13,
};

static long syscall(long num, long a, long b, long c, long d, long e, long f)
{
    register long a0 asm("a0") = a, a1 asm("a1") = b, a2 asm("a2") = c;
    register long a3 asm("a3") = d, a4 asm("a4") = e, a5 asm("a5") = f;
    register long a7 asm("a7") = num;
    asm volatile ("ecall" : "+r"(a0)
        : "r"(a1), "r"(a2), "r"(a3), "r"(a4), "r"(a5), "r"(a7) : "memory");
    return a0;
}

static void print(const char *text)
{
    unsigned long len = 0;
    while (text[len]) len++;
    syscall(SYS_WRITE, 1, (long)text, len, 0, 0, 0);
}

static void finish(int code)
{
    syscall(SYS_EXIT, code, 0, 0, 0, 0, 0);
    __builtin_unreachable();
}

struct shmid_ds {
    int key;
    unsigned uid, gid, cuid, cgid, mode;
    unsigned short seq, pad;
    unsigned long unused1, unused2;
    unsigned long size, atime, dtime, ctime;
    int cpid, lpid;
    unsigned long nattch, unused4, unused5;
};
_Static_assert(sizeof(struct shmid_ds) == 112, "RV64 shmid64_ds size");
_Static_assert(__builtin_offsetof(struct shmid_ds, nattch) == 88, "RV64 nattch offset");

#define PROBE_KEY 0x5821

#ifdef LEAF
void _start(void)
{
    struct shmid_ds state;
    long id = syscall(SYS_SHMGET, PROBE_KEY, 0, 0, 0, 0, 0);
    if (id < 0 || syscall(SYS_SHMCTL, id, IPC_STAT, (long)&state, 0, 0, 0) != 0
        || state.nattch != 2) {
        print("ALVENX_SYSV_FAIL EXEC_LEAF_STILL_ATTACHED\n");
        finish(3);
    }
    print("ALVENX_SYSV_EXEC_LEAF\n");
    finish(0);
}
#else

static void check(int success, const char *label)
{
    if (success) return;
    print("ALVENX_SYSV_FAIL\n");
    print(label);
    finish(1);
}

static long get(int key, long size, int flags)
{
    return syscall(SYS_SHMGET, key, size, flags, 0, 0, 0);
}

static long ctl(long id, int flag, struct shmid_ds *data)
{
    return syscall(SYS_SHMCTL, id, flag, (long)data, 0, 0, 0);
}

static void stat(long id, struct shmid_ds *state, unsigned long count)
{
    check(ctl(id, IPC_STAT, state) == 0 && state->nattch == count, "IPC_STAT ABI and attachment count\n");
}

static long attach(long id, int flags)
{
    long addr = syscall(SYS_SHMAT, id, 0, flags, 0, 0, 0);
    check(addr > 0, "attach\n");
    return addr;
}

static void detach(long addr)
{
    check(syscall(SYS_SHMDT, addr, 0, 0, 0, 0, 0) == 0, "detach\n");
}

static long fork(void)
{
    long pid = syscall(SYS_CLONE, SIGCHLD, 0, 0, 0, 0, 0);
    check(pid >= 0, "fork\n");
    return pid;
}

static void wait(long pid)
{
    int status = -1;
    check(syscall(SYS_WAIT4, pid, (long)&status, 0, 0, 0, 0) == pid && status == 0,
          "wait for successful child\n");
}

static volatile long child_attachment;
static unsigned char child_stack[4096] __attribute__((aligned(16)));

/* Set an independent stack before branching into the C child. */
extern long clone_vm(void *stack, void (*entry)(void));
__asm__(
    ".global clone_vm\n"
    "clone_vm:\n"
    "mv t0, a1\n"
    "mv a1, a0\n"
    "li a0, 0x111\n"
    "li a2, 0\n"
    "li a3, 0\n"
    "li a4, 0\n"
    "li a7, 220\n"
    "ecall\n"
    "beqz a0, 1f\n"
    "ret\n"
    "1: jr t0\n"
);

static void shared_vm_child(void)
{
    struct shmid_ds state;
    long id = get(PROBE_KEY, 0, 0);
    check(id > 0, "CLONE_VM child gets segment\n");
    stat(id, &state, 2);
    child_attachment = attach(id, 0);
    stat(id, &state, 3);
    finish(0);
}

void _start(void)
{
    const int key = PROBE_KEY;
    struct shmid_ds state;
    check(get(key, 0, 0) == -ENOENT, "missing keyed lookup\n");
    check(get(IPC_PRIVATE, 0, 0600) == -EINVAL, "zero size allocation\n");

    long id = get(key, 8201, IPC_CREAT | IPC_EXCL | 0600);
    check(id > 0, "keyed creation\n");
    check(get(key, 4, 0600) == id, "keyed lookup existing\n");
    check(get(key, 8202, 0600) == -EINVAL, "lookup exceeding segment size\n");
    check(get(key, 4, IPC_CREAT | IPC_EXCL | 0600) == -EEXIST, "exclusive creation\n");
    stat(id, &state, 0);
    check(state.key == key && state.size == 8201 && (state.mode & 0777) == 0600
          && state.cpid > 0, "IPC_STAT metadata\n");
    state.mode = 0640;
    check(ctl(id, IPC_SET, &state) == 0, "IPC_SET\n");
    stat(id, &state, 0);
    check((state.mode & 0777) == 0640, "IPC_SET mode round trip\n");
    print("ALVENX_SYSV_PASS KEY_AND_METADATA\n");

    long one = attach(id, 0), two = attach(id, 0), readonly = attach(id, SHM_RDONLY);
    check(one != two && one != readonly && two != readonly, "different virtual addresses\n");
    volatile unsigned char *a = (void *)one, *b = (void *)two, *c = (void *)readonly;
    check(a[0] == 0 && b[4096] == 0 && c[8200] == 0, "lazy zero pages\n");
    a[0] = 71;
    b[4096] = 83;
    check(a[4096] == 83 && b[0] == 71 && c[4096] == 83, "shared by segment page offset\n");
    check(syscall(SYS_MPROTECT, readonly, 4096, PROT_READ | PROT_WRITE, 0, 0, 0) == -EACCES,
          "read-only attach disallows write upgrade\n");
    detach(readonly);
    stat(id, &state, 2);
    print("ALVENX_SYSV_PASS MULTIPLE_ALIASES_AND_READONLY\n");

    long child = fork();
    if (child == 0) {
        stat(id, &state, 4);
        b[0] = 41;
        a[8200] = 45;
        finish(0);
    }
    wait(child);
    check(a[0] == 41 && b[8200] == 45, "fork kept shared memory writable\n");
    stat(id, &state, 2);
    print("ALVENX_SYSV_PASS FORK_AND_EXIT\n");

    child = clone_vm(child_stack + sizeof(child_stack), shared_vm_child);
    check(child > 0, "CLONE_VM child creation\n");
    wait(child);
    stat(id, &state, 3);
    check(child_attachment > 0, "CLONE_VM child published attachment\n");
    detach(child_attachment);
    stat(id, &state, 2);
    print("ALVENX_SYSV_PASS CLONE_VM_OWNERSHIP\n");

    child = fork();
    if (child == 0) {
        const char path[] = "/glibc/exec-leaf";
        const char *args[2] = {path, 0};
        const char *env[1] = {0};
        syscall(SYS_EXECVE, (long)path, (long)args, (long)env, 0, 0, 0);
        finish(2);
    }
    wait(child);
    stat(id, &state, 2);
    check(a[0] == 41, "exec child's parent retains attachments\n");
    print("ALVENX_SYSV_PASS EXEC_DETACH\n");

    check(ctl(id, IPC_RMID, 0) == 0, "mark for removal\n");
    stat(id, &state, 2);
    check((state.mode & SHM_DEST) != 0, "pending removal stat\n");
    check(get(key, 0, 0) == -ENOENT, "removed key released\n");
    long new_id = get(key, 4096, IPC_CREAT | IPC_EXCL | 0600);
    check(new_id > 0 && new_id != id, "reuse key for different segment\n");
    check(ctl(new_id, IPC_RMID, 0) == 0 && ctl(new_id, IPC_STAT, &state) == -EINVAL,
          "immediate removal without attachments\n");
    check(a[0] == 41 && b[4096] == 83, "old mapping survives IPC_RMID\n");
    print("ALVENX_SYSV_PASS DEFERRED_REMOVAL_AND_KEY_REUSE\n");

    check(syscall(SYS_MUNMAP, one, 4096, 0, 0, 0, 0) == 0, "partial munmap\n");
    stat(id, &state, 2);
    long small = get(IPC_PRIVATE, 4096, 0600);
    check(small > 0, "allocate small private segment\n");
    long small_address = attach(small, 0);
    check(small_address != one, "automatic placement skips old attachment base\n");
    detach(small_address);
    check(ctl(small, IPC_RMID, 0) == 0, "remove small private segment\n");
    print("ALVENX_SYSV_PASS AUTO_PLACEMENT_SKIPS_STALE_BASE\n");
    long replacement = syscall(SYS_MMAP, one, 4096, PROT_READ | PROT_WRITE,
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0);
    check(replacement == one, "replace hole with private memory\n");
    a[0] = 97;
    detach(one);
    check(a[0] == 97 && b[0] == 41, "shmdt preserved replaced page\n");
    stat(id, &state, 1);
    detach(two);
    check(ctl(id, IPC_STAT, &state) == -EINVAL, "final detach removes ID\n");
    print("ALVENX_SYSV_PASS PARTIAL_UNMAP_AND_LAST_DETACH\n");
    long heap = syscall(SYS_BRK, 0, 0, 0, 0, 0, 0);
    long tail = ((heap + 4095) & ~4095L) + 4096;
    check(heap > 0 && syscall(SYS_BRK, tail + 4096, 0, 0, 0, 0, 0) == tail + 4096,
          "grow heap for SHM_REMAP\n");
    long heap_id = get(IPC_PRIVATE, 4096, 0600);
    check(heap_id > 0 && syscall(SYS_SHMAT, heap_id, tail, SHM_REMAP, 0, 0, 0) == tail,
          "SHM_REMAP onto heap tail\n");
    check(ctl(heap_id, IPC_RMID, 0) == 0, "mark heap segment for removal\n");
    check(syscall(SYS_BRK, heap, 0, 0, 0, 0, 0) == heap, "shrink remapped heap tail\n");
    check(ctl(heap_id, IPC_STAT, &state) == -EINVAL, "brk releases attachment\n");
    check(syscall(SYS_SHMDT, tail, 0, 0, 0, 0, 0) == -EINVAL, "old heap attachment gone\n");
    print("ALVENX_SYSV_PASS HEAP_SHRINK_DETACH\n");

    print("ALVENX_SYSV_OK\n");
    finish(0);
}
#endif
