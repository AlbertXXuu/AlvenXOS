#!/usr/bin/env python3
"""Recreate AlvenXOS's local EXT4 + FAT16 test disk, without mount or root.

Input (rv or la): sdcard-<arch>.img or its .xz release asset, see Makefile
https://github.com/oscomp/testsuits-for-oskernel/releases/tag/pre-20250615
The SHA-256 checks cover the uncompressed disk, FAT seed and whole MBR image.
The second partition is a team fixture for /dev/vda2, not an upstream asset.

Layout from the team's 2026-11-30 compose-mbr.py, also used for LoongArch.
The FAT16 seed was produced with fatfs 0.4.0, default features disabled,
std + alloc + lfn + unicode, format_volume(FatType::Fat16), then one file
PROBE.TXT containing ALVENX_FAT16_REAL_BYTES. The formatter's nonbootable
sector is preserved below. See compat/vendor/fatfs/src/boot_sector.rs and
compat/vendor/fatfs/LICENSE.txt (MIT, Copyright 2017 Rafał Harabień).
"""

import argparse
import hashlib
import lzma
import os
from pathlib import Path
import struct
import tempfile


# Each tuple is (upstream raw EXT4, locally composed disk).
DIGESTS = {
    "rv": ("95973543db6b84a9a5e70f30da466ce292867aff5b689fb14c88dc9406e378b8",
           "d6cc78e723533edacdf09e3133bebdd97e0c763c00bd57547daa0b8b4549a7ed"),
    "la": ("1aa79d03cf41e2a80ae4ed43771101c1e67ec8db41c3c20b77792fe6b1b85b50",
           "9b6ad5b4faa5f19313fac5d029f1ba6289252206568068e62d5b1c1cd6c2bbf7"),
}
FAT_SHA256 = "b41447cd780e4975bd1ac757b2814dc250497f758fc48bbf6a61b939c854e50b"
SECTOR = 512
GAP = 2048
EXT4_SECTORS = 8388608
FAT_SECTORS = 32768
SIZE = (GAP + EXT4_SECTORS + FAT_SECTORS + GAP) * SECTOR
CHUNK = 4 * 1024 * 1024


def check(label, actual, expected):
    if actual != expected:
        raise ValueError(f"{label}: got {actual}, expected {expected}")


def mbr():
    sector = bytearray(SECTOR)
    struct.pack_into("<I", sector, 440, 0x4E45564C)
    chs = b"\xfe\xff\xff"
    for offset, kind, start, count in (
        (446, 0x83, GAP, EXT4_SECTORS),
        (462, 0x06, GAP + EXT4_SECTORS, FAT_SECTORS),
    ):
        struct.pack_into("<B3sB3sII", sector, offset, 0, chs, kind, chs, start, count)
    sector[510:] = b"\x55\xaa"
    return sector


def fat16():
    """Only FAT-relative sectors 0, 1, 64, 65, 128, 129 and 161 contain data."""
    data = bytearray(FAT_SECTORS * SECTOR)
    boot = bytes.fromhex(
        "eb3c904d 5357494e 342e3100 02020100 02000200 80f84000 20004000 00000000"
        "00000000 80002978 5634124e 4f204e41 4d452020 20204641 54313620 20200e1f"
        "be5b7cac 22c0740b 56b40ebb 0700cd10 5eebf032 e4cd16cd 19ebfe"
    ) + (b"This is not a bootable disk.  Please insert a bootable floppy and\r\n"
         b"press any key to try again ... \r\n")
    data[:len(boot)] = boot
    data[510:512] = b"\x55\xaa"

    # Two FATs, 64 sectors each. Cluster 2 holds the only file.
    for start in (1, 65):
        pos = start * SECTOR
        data[pos:pos + 6] = bytes.fromhex("f8ff ffff ffff")
        end = (start + 64) * SECTOR
        data[end - 158:end] = b"\xff" * 158

    # One long name entry and its 8.3 alias in the root directory.
    content = b"ALVENX_FAT16_REAL_BYTES"
    pos = 129 * SECTOR
    data[pos:pos + 32] = bytes.fromhex(
        "41500052 004f0042 0045000f 00822e00 54005800 54000000 ffff0000 ffffffff"
    )
    struct.pack_into("<11s15xHI", data, pos + 32, b"PROBE   TXT", 2, len(content))
    pos = 161 * SECTOR
    data[pos:pos + len(content)] = content
    check("FAT16", hashlib.sha256(data).hexdigest(), FAT_SHA256)
    return data


def blocks(source, root_hash):
    yield mbr()
    yield bytes((GAP - 1) * SECTOR)
    raw = hashlib.sha256()
    remaining = EXT4_SECTORS * SECTOR
    opener = lzma.open if source.suffix == ".xz" else open
    with opener(source, "rb") as stream:
        while remaining:
            block = stream.read(min(CHUNK, remaining))
            if not block:
                raise ValueError(f"short EXT4 image: {remaining} bytes missing")
            raw.update(block)
            remaining -= len(block)
            yield block
        if stream.read(1):
            raise ValueError("EXT4 image exceeds 4 GiB")
    check("EXT4", raw.hexdigest(), root_hash)
    yield fat16()
    yield bytes(GAP * SECTOR)


def compose(source, arch, output):
    root_hash, disk_hash = DIGESTS[arch]
    if output is None:
        disk = hashlib.sha256()
        for block in blocks(source, root_hash):
            disk.update(block)
    else:
        if os.path.lexists(output):
            raise FileExistsError(f"destination already exists: {output}")
        # Publish by hard link only after re-reading the entire staged output.
        # Unlike rename, link also refuses a destination created concurrently.
        with tempfile.TemporaryDirectory(dir=output.parent) as temp:
            staged = Path(temp) / "disk.img"
            zeros = bytes(CHUNK)
            with staged.open("xb") as stream:
                for block in blocks(source, root_hash):
                    if block == zeros:
                        stream.seek(CHUNK, os.SEEK_CUR)
                    else:
                        stream.write(block)
            check("disk size", staged.stat().st_size, SIZE)
            disk = hashlib.sha256()
            with staged.open("rb") as stream:
                while block := stream.read(CHUNK):
                    disk.update(block)
            check("output SHA-256", disk.hexdigest(), disk_hash)
            os.link(staged, output)

    check("disk SHA-256", disk.hexdigest(), disk_hash)
    print(f"EXT4 {root_hash}\nFAT16 {FAT_SHA256}\nMBR disk {disk_hash}")
    print(f"{output or 'verified in memory'} ({SIZE} bytes)")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("arch", choices=DIGESTS)
    parser.add_argument("source", type=Path, help="raw sdcard-*.img or .img.xz")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("-o", "--output", type=Path, help="new path on a hard-link capable filesystem")
    mode.add_argument("--check", action="store_true", help="verify without creating an image")
    args = parser.parse_args()
    try:
        compose(args.source, args.arch, args.output)
    except (OSError, EOFError, lzma.LZMAError, ValueError) as error:
        parser.exit(1, f"compose_media: {error}\n")
