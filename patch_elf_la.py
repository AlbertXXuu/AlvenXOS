#!/usr/bin/env python3
"""Patch the LoongArch64 kernel ELF to use physical addresses.

This script lowers each LOAD segment's VirtAddr and PhysAddr to their
low 32 bits (physical addresses), and updates the entry point.
This is needed because:
1. QEMU LoongArch64 loads kernel at physical addresses
2. The trampoline sets up DMW for identity-mapped VSEG 0x0
3. The kernel is linked at physical address (0x8000_0000) for direct boot
"""

import struct
import sys
import os

def patch_elf(input_path, output_path=None):
    if output_path is None:
        base, ext = os.path.splitext(input_path)
        output_path = f"{base}-patched{ext}"

    with open(input_path, 'rb') as f:
        data = bytearray(f.read())

    # ELF header
    if data[:4] != b'\x7fELF':
        raise ValueError("Not an ELF file")

    ei_class = data[4]  # 1=32-bit, 2=64-bit
    if ei_class == 1:
        raise ValueError("32-bit ELF not expected")
    elif ei_class == 2:
        # 64-bit ELF header
        e_entry = struct.unpack_from('<Q', data, 24)[0]
        e_phoff = struct.unpack_from('<Q', data, 32)[0]
        e_phentsize = struct.unpack_from('<H', data, 54)[0]
        e_phnum = struct.unpack_from('<H', data, 56)[0]
        # 64-bit program header: p_type(4) p_flags(4) p_offset(8) p_vaddr(8) p_paddr(8) ...
        p_vaddr_offset = 4 + 4 + 8       # offset to p_vaddr in 64-bit phdr
        p_paddr_offset = 4 + 4 + 8 + 8   # offset to p_paddr in 64-bit phdr
    else:
        raise ValueError(f"Unknown ELF class: {ei_class}")

    print(f"Original entry point: {e_entry:#018x}")
    print(f"Program headers: offset={e_phoff:#x}, entry_size={e_phentsize}, count={e_phnum}")

    # Patch entry point: ensure lower 32 bits (physical address)
    if e_entry > 0xFFFFFFFF:
        new_entry = e_entry & 0xFFFFFFFF
        struct.pack_into('<Q', data, 24, new_entry)
        print(f"Patched entry point: {e_entry:#018x} -> {new_entry:#018x}")
    else:
        print(f"Entry point: {e_entry:#018x} (already physical)")

    n_patched = 0
    for i in range(e_phnum):
        phdr_off = e_phoff + i * e_phentsize
        p_type = struct.unpack_from('<I', data, phdr_off)[0]
        if p_type == 1:  # PT_LOAD
            p_vaddr = struct.unpack_from('<Q', data, phdr_off + p_vaddr_offset)[0]
            p_paddr = struct.unpack_from('<Q', data, phdr_off + p_paddr_offset)[0]

            # Use lower 32 bits as physical address for both
            new_vaddr = p_vaddr & 0xFFFFFFFF
            new_paddr = p_paddr & 0xFFFFFFFF

            if new_vaddr != p_vaddr or new_paddr != p_paddr:
                print(f"  LOAD segment: vaddr {p_vaddr:#018x} -> {new_vaddr:#018x}, "
                      f"paddr {p_paddr:#018x} -> {new_paddr:#018x}")
                struct.pack_into('<Q', data, phdr_off + p_vaddr_offset, new_vaddr)
                struct.pack_into('<Q', data, phdr_off + p_paddr_offset, new_paddr)
                n_patched += 1
            else:
                print(f"  LOAD segment: vaddr {p_vaddr:#018x}, paddr {p_paddr:#018x} (unchanged)")

    print(f"Patched {n_patched} LOAD segments")
    print(f"Output: {output_path}")

    with open(output_path, 'wb') as f:
        f.write(data)

    return output_path

if __name__ == '__main__':
    if len(sys.argv) < 2:
        print(f"Usage: {sys.argv[0]} <input_elf> [output_elf]")
        sys.exit(1)
    input_path = sys.argv[1]
    output_path = sys.argv[2] if len(sys.argv) > 2 else None
    patch_elf(input_path, output_path)
