#!/usr/bin/env python3
"""Prepare the LoongArch kernel ELF before adding the boot trampoline."""

from patch_elf import main


if __name__ == "__main__":
    main("loongarch64")
