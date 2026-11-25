#!/usr/bin/env python3
"""Prepare a RISC-V kernel ELF for QEMU system emulation."""

import argparse
import os
from pathlib import Path
import stat
import struct
import tempfile


ELF_HEADER = struct.Struct("<16sHHIQQQIHHHHHH")
PROGRAM_HEADER = struct.Struct("<IIQQQQQQ")
PT_LOAD = 1

# Match the physical-to-virtual offsets in platconfig/*-qemu-virt.toml.
PLATFORMS = {
    "riscv64": (243, 0xFFFFFFC000000000),
    "loongarch64": (258, 0xFFFF000000000000),
}


def patch_image(image: bytearray, architecture: str) -> None:
    machine, address_offset = PLATFORMS[architecture]
    if len(image) < ELF_HEADER.size or image[:7] != b"\x7fELF\x02\x01\x01":
        raise ValueError("expected a 64-bit little-endian ELF")

    _, kind, elf_machine, _, entry, table, _, _, _, stride, count, *_ = (
        ELF_HEADER.unpack_from(image)
    )
    if kind != 2 or elf_machine != machine:
        raise ValueError(f"expected a {architecture} executable")
    table_end = table + count * stride
    if (
        stride != PROGRAM_HEADER.size or not count
        or table < ELF_HEADER.size or table_end > len(image)
    ):
        raise ValueError("invalid ELF program header table")

    if entry >= address_offset:
        struct.pack_into("<Q", image, 24, entry - address_offset)

    for position in range(table, table_end, stride):
        segment_type, _, _, virtual, physical, *_ = PROGRAM_HEADER.unpack_from(
            image, position
        )
        if segment_type != PT_LOAD:
            continue
        if physical >= address_offset:
            struct.pack_into("<Q", image, position + 24, physical - address_offset)
        if architecture == "loongarch64" and virtual >= address_offset:
            struct.pack_into("<Q", image, position + 16, virtual - address_offset)


def main(architecture: str) -> None:
    parser = argparse.ArgumentParser(description=f"Prepare a {architecture} kernel ELF")
    parser.add_argument("source", type=Path)
    parser.add_argument("output", type=Path, nargs="?")
    args = parser.parse_args()
    destination = args.output or args.source
    temporary = None
    try:
        image = bytearray(args.source.read_bytes())
        patch_image(image, architecture)
        with tempfile.NamedTemporaryFile(dir=destination.parent, delete=False) as output:
            temporary = Path(output.name)
            output.write(image)
        temporary.chmod(stat.S_IMODE(args.source.stat().st_mode))
        os.replace(temporary, destination)
    except (OSError, ValueError) as error:
        parser.exit(1, f"{parser.prog}: {error}\n")
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


if __name__ == "__main__":
    main("riscv64")
