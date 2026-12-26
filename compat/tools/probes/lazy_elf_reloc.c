/* RV64: riscv64-linux-gnu-gcc -O2 -nostdlib -fPIE -pie -fno-builtin -fno-stack-protector
 * -Wl,--no-dynamic-linker,--no-relax -o brk lazy_elf_reloc.c
 */
asm(".pushsection .note.xinos.lazy_reloc,\"a\",@note\n"
    ".balign 4\n"
    ".long 6, 4, 1\n"
    ".asciz \"XINOS\"\n"
    ".balign 4\n"
    ".long 1\n"
    ".popsection\n");

enum { PAGE_SIZE = 4096, PAGE_COUNT = 2048 };
static const unsigned long target[] __attribute__((used)) = { 21, 42 };

/* Keep a real R_RISCV_RELATIVE on each page and exercise a nonzero addend. */
asm(".pushsection .data.reloc_probe,\"aw\",@progbits\n"
    ".balign 4096\n"
    ".local slots\n"
    "slots:\n"
    ".rept 2048\n"
    ".dword target + 8\n"
    ".zero 4088\n"
    ".endr\n"
    ".popsection\n");

struct slot {
    const unsigned long *volatile ptr;
    unsigned char bytes[PAGE_SIZE - sizeof(void *)];
};
extern struct slot slots[PAGE_COUNT] __attribute__((visibility("hidden")));

static long syscall(long number, long a, long b, long c) {
    register long x0 asm("a0") = a;
    register long x1 asm("a1") = b;
    register long x2 asm("a2") = c;
    register long x3 asm("a3") = 0;
    register long x4 asm("a4") = 0;
    register long nr asm("a7") = number;
    asm volatile("ecall" : "+r"(x0) : "r"(x1), "r"(x2), "r"(x3), "r"(x4), "r"(nr) : "memory");
    return x0;
}

static void print(const char *s) {
    long len = 0;
    while (s[len]) ++len;
    syscall(64, 1, (long)s, len);
}

static __attribute__((noreturn)) void finish(int code) {
    syscall(93, code, 0, 0);
    for (;;) asm volatile("unimp");
}

static void check_slot(int index) {
    const unsigned long *ptr = slots[index].ptr;
    if (ptr != &target[1] || *ptr != 42) {
        print("ELF_RELOC_FAIL pointer\n");
        finish(1);
    }
}

void _start(void) {
    check_slot(0);
    /* Small syscall writes and stores must preserve relocations on cold pages. */
    if (syscall(113, 1, (long)&slots[1].bytes[0], 0) != 0) finish(2);
    check_slot(1);
    slots[2].bytes[0] = 19;
    check_slot(2);

    /* A cold page can be protected and then read by the child via fork. */
    if (syscall(226, (long)&slots[PAGE_COUNT - 1], PAGE_SIZE, 1) != 0) finish(3);
    long child = syscall(220, 17, 0, 0);
    if (child == 0) {
        check_slot(PAGE_COUNT - 1);
        slots[0].ptr = &target[0];
        finish(0);
    }
    int status = -1;
    if (child < 0 || syscall(260, child, (long)&status, 0) != child || status != 0) finish(4);
    check_slot(0);
    check_slot(PAGE_COUNT - 1);

    /* Unmap an untouched relocated page. */
    if (syscall(215, (long)&slots[PAGE_COUNT - 2], PAGE_SIZE, 0) != 0) finish(5);
    print("ELF_RELOC_PASS\n");
    finish(0);
}
