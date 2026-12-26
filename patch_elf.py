#!/usr/bin/env python3
"""Patch the RISC-V kernel ELF to have low 32-bit physical addresses.

QEMU 10.0 interprets the ELF PhysAddr literally, so 0xffffffc080800000
is seen as a 64-bit address beyond the physical RAM.  This script
lowers each LOAD segment's PhysAddr to match the actual physical
address (VirtAddr & 0xffffffff) while leaving VirtAddr unchanged.
"""

import struct
import sys
import os

def patch_elf(input_path, output_path=None):
    if output_path is None:
        output_path = input_path

    with open(input_path, 'rb') as f:
        data = bytearray(f.read())

    # ELF header
    if data[:4] != b'\x7fELF':
        raise ValueError("Not an ELF file")

    # e_phoff and e_phnum
    ei_class = data[4]  # 1=32-bit, 2=64-bit
    if ei_class == 1:
        raise ValueError("32-bit ELF not expected for RISC-V kernel")
    elif ei_class == 2:
        e_phoff = struct.unpack_from('<Q', data, 32)[0]
        e_phentsize = struct.unpack_from('<H', data, 54)[0]
        e_phnum = struct.unpack_from('<H', data, 56)[0]
        # 64-bit program header: p_type(4) p_flags(4) p_offset(8) p_vaddr(8) p_paddr(8) ...
        p_paddr_offset = 4 + 4 + 8 + 8  # offset to p_paddr in 64-bit phdr
        p_vaddr_offset = 4 + 4 + 8       # offset to p_vaddr
        p_type_offset = 0
    else:
        raise ValueError(f"Unknown ELF class: {ei_class}")

    print(f"e_phoff={e_phoff:#x}, e_phentsize={e_phentsize}, e_phnum={e_phnum}")

    n_patched = 0
    for i in range(e_phnum):
        phdr_off = e_phoff + i * e_phentsize
        p_type = struct.unpack_from('<I', data, phdr_off)[0]
        if p_type == 1:  # PT_LOAD
            p_vaddr = struct.unpack_from('<Q', data, phdr_off + p_vaddr_offset)[0]
            p_paddr = struct.unpack_from('<Q', data, phdr_off + p_paddr_offset)[0]
            # The real physical address is the lower 32 bits (or lower portion)
            # Physical address = low 32 bits of original PhysAddr
            # (kernel uses phys-virt-offset = 0xffffffc000000000,
            #  so the real physical address is always in low 32 bits)
            new_paddr = p_paddr & 0xFFFFFFFF
            if new_paddr != p_paddr:
                print(f"  PHDR {i}: PhysAddr {p_paddr:#018x} -> {new_paddr:#018x} (VirtAddr={p_vaddr:#018x})")
                struct.pack_into('<Q', data, phdr_off + p_paddr_offset, new_paddr)
                n_patched += 1

    # Also patch entry point to physical address
    e_entry = struct.unpack_from('<Q', data, 24)[0]
    new_entry = e_entry & 0xFFFFFFFF
    if new_entry != e_entry:
        print(f"Entry point: {e_entry:#018x} -> {new_entry:#018x}")
        struct.pack_into('<Q', data, 24, new_entry)
        n_patched += 1
    else:
        print(f"Entry point: {e_entry:#018x} (unchanged)")
    print(f"Patched {n_patched} items.")

    with open(output_path, 'wb') as f:
        f.write(data)

    os.chmod(output_path, os.stat(input_path).st_mode)

if __name__ == '__main__':
    if len(sys.argv) < 2:
        print(f"Usage: {sys.argv[0]} <elf-file> [output-file]")
        sys.exit(1)

    patch_elf(sys.argv[1], sys.argv[2] if len(sys.argv) > 2 else None)
