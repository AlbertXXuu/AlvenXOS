#include "raw.h"

void helper_main(long argc, char **argv)
{
    CHECK(argc == 3);
    CHECK(send(argv[1][0] - '0', "E", 1) == 1);
    char ch = 0;
    CHECK(receive(argv[2][0] - '0', &ch, 1) == 1 && ch == 'Q');
    finish(42);
}

asm(".globl _start\n"
    "_start:\n"
    "ld a0,0(sp)\n"
    "addi a1,sp,8\n"
    "tail helper_main\n");
