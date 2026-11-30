//! Opt-in RV64 relative relocations for freestanding PIEs with no interpreter.
//!
//! ELF note XINOS, type 1, descriptor u32 version 1 delegates relocation to
//! the kernel. The program must leave its own relocation table untouched.

use axerrno::{AxError, AxResult};
use axmm::PageSource;
use memory_addr::{MemoryAddr, VirtAddr};

use super::alloc::vec::Vec;
use super::{ET_DYN, Elf64Ehdr, Elf64Phdr, PF_W, PF_X, PT_INTERP, PT_LOAD, read_u32, read_u64};

const PT_DYNAMIC: u32 = 2;
const PT_NOTE: u32 = 4;
const EM_RISCV: u16 = 243;
const R_RISCV_RELATIVE: u64 = 3; // Also requires a zero symbol index in r_info.
const RELA_SIZE: usize = 24;
const WORD_SIZE: usize = size_of::<u64>();
const DT_RELA: u64 = 7;
const DT_RELASZ: u64 = 8;
const DT_RELAENT: u64 = 9;

#[derive(Clone, Copy)]
pub(super) struct Relocation {
    addr: usize,
    value: u64,
}

pub(super) struct ImagePages {
    file_start: usize,
    file_bytes: Vec<u8>,
    relocations: Vec<Relocation>,
}

impl ImagePages {
    pub(super) fn new(
        file_start: usize,
        bytes: &[u8],
        relocations: Vec<Relocation>,
    ) -> AxResult<Self> {
        // Do not retain zero padding at the end of a segment. In particular,
        // RELA slots can have their initial value entirely in the addend table.
        let mut words = bytes.chunks_exact(WORD_SIZE);
        let end = if words.remainder().iter().any(|&byte| byte != 0) {
            bytes.len()
        } else {
            words
                .rposition(|word| read_u64(word, 0) != 0)
                .map_or(0, |i| (i + 1) * WORD_SIZE)
        };
        let mut file_bytes = Vec::new();
        file_bytes
            .try_reserve_exact(end)
            .map_err(|_| AxError::NoMemory)?;
        file_bytes.extend_from_slice(&bytes[..end]);
        Ok(Self {
            file_start,
            file_bytes,
            relocations,
        })
    }
}

impl PageSource for ImagePages {
    fn copy_to(&self, start: VirtAddr, output: &mut [u8]) {
        let start = start.as_usize();
        let end = start + output.len();
        let first = start.max(self.file_start);
        let last = end.min(self.file_start + self.file_bytes.len());
        if first < last {
            output[first - start..last - start]
                .copy_from_slice(&self.file_bytes[first - self.file_start..last - self.file_start]);
        }
        // A kernel read can request only part of a relocated word.
        let first_slot = start & !(WORD_SIZE - 1);
        let index = self
            .relocations
            .partition_point(|reloc| reloc.addr < first_slot);
        for reloc in self.relocations[index..]
            .iter()
            .take_while(|reloc| reloc.addr < end)
        {
            let bytes = reloc.value.to_le_bytes();
            let first = start.max(reloc.addr);
            let last = end.min(reloc.addr + WORD_SIZE);
            output[first - start..last - start]
                .copy_from_slice(&bytes[first - reloc.addr..last - reloc.addr]);
        }
    }
}

fn note_version(mut bytes: &[u8]) -> Option<u32> {
    // Each note has a 12-byte header followed by separately 4-byte-aligned fields.
    while bytes.len() >= 12 {
        let name_len = read_u32(bytes, 0) as usize;
        let desc_len = read_u32(bytes, 4) as usize;
        let desc_offset = 12 + name_len.next_multiple_of(4);
        let next = desc_offset + desc_len.next_multiple_of(4);
        let note = bytes.get(..next)?;
        if read_u32(note, 8) == 1 && &note[12..12 + name_len] == b"XINOS\0" {
            return Some(if desc_len == 4 {
                read_u32(note, desc_offset)
            } else {
                0
            });
        }
        bytes = &bytes[next..];
    }
    None
}

fn rela_table<'a>(data: &'a [u8], headers: &[Elf64Phdr]) -> AxResult<&'a [u8]> {
    let mut dynamic = headers.iter().filter(|p| p.p_type == PT_DYNAMIC);
    let entries = dynamic
        .next()
        .ok_or(AxError::InvalidInput)?
        .file_data(data)?;
    if dynamic.next().is_some() || entries.len() % 16 != 0 {
        return Err(AxError::InvalidInput);
    }

    let (mut address, mut size, mut entry_size) = (None, None, None);
    let mut ended = false;
    for entry in entries.chunks_exact(16) {
        let value = read_u64(entry, 8) as usize;
        let field = match read_u64(entry, 0) {
            0 => {
                ended = true;
                break;
            }
            DT_RELA => &mut address,
            DT_RELASZ => &mut size,
            DT_RELAENT => &mut entry_size,
            // HASH, STRTAB, SYMTAB, STRSZ, SYMENT, DEBUG, GNU_HASH, FLAGS_1,
            // and RELACOUNT are metadata. The only supported flag is BIND_NOW.
            4 | 5 | 6 | 10 | 11 | 21 | 0x6fff_fef5 | 0x6fff_fffb | 0x6fff_fff9 => continue,
            30 if value & !8 == 0 => continue,
            _ => return Err(AxError::InvalidInput),
        };
        if field.replace(value).is_some() {
            return Err(AxError::InvalidInput);
        }
    }
    let (Some(address), Some(size), Some(RELA_SIZE)) = (address, size, entry_size) else {
        return Err(AxError::InvalidInput);
    };
    if !ended || size == 0 || size % RELA_SIZE != 0 {
        return Err(AxError::InvalidInput);
    }
    for load in headers.iter().filter(|p| p.p_type == PT_LOAD) {
        if let Some(offset) = address.checked_sub(load.p_vaddr as usize) {
            let end = offset.checked_add(size).ok_or(AxError::InvalidInput)?;
            if end <= load.p_filesz as usize {
                return Ok(&load.file_data(data)?[offset..end]);
            }
        }
    }
    Err(AxError::InvalidInput)
}

/// Validates all relocation records and indexes them by their target segment.
pub(super) fn parse(
    data: &[u8],
    ehdr: &Elf64Ehdr,
    headers: &[Elf64Phdr],
    bias: usize,
) -> AxResult<Vec<Vec<Relocation>>> {
    if !cfg!(target_arch = "riscv64")
        || ehdr.e_type != ET_DYN
        || ehdr.e_machine != EM_RISCV
        || headers.iter().any(|p| p.p_type == PT_INTERP)
    {
        return Ok(Vec::new());
    }
    let version = headers
        .iter()
        .filter(|p| p.p_type == PT_NOTE)
        .find_map(|p| p.file_data(data).ok().and_then(note_version));
    match version {
        None => return Ok(Vec::new()),
        Some(1) => {}
        _ => return Err(AxError::InvalidInput),
    }

    let table = rela_table(data, headers)?;
    let mut segments = Vec::new();
    segments
        .try_reserve_exact(headers.len())
        .map_err(|_| AxError::NoMemory)?;
    segments.resize_with(headers.len(), Vec::new);
    for entry in table.chunks_exact(RELA_SIZE) {
        let offset = read_u64(entry, 0) as usize;
        if read_u64(entry, 8) != R_RISCV_RELATIVE || offset % WORD_SIZE != 0 {
            return Err(AxError::InvalidInput);
        }
        let index = headers
            .iter()
            .position(|p| {
                p.p_type == PT_LOAD
                    && p.p_flags & (PF_W | PF_X) == PF_W
                    && offset.checked_sub(p.p_vaddr as usize).is_some_and(|delta| {
                        (p.p_memsz as usize)
                            .checked_sub(delta)
                            .is_some_and(|n| n >= WORD_SIZE)
                    })
            })
            .ok_or(AxError::InvalidInput)?;
        let addr = bias.checked_add(offset).ok_or(AxError::InvalidInput)?;
        let value = (bias as u64).wrapping_add(read_u64(entry, 16));
        segments[index]
            .try_reserve(1)
            .map_err(|_| AxError::NoMemory)?;
        segments[index].push(Relocation { addr, value });
    }
    for segment in &mut segments {
        segment.sort_unstable_by_key(|reloc| reloc.addr);
        if segment.windows(2).any(|pair| pair[0].addr == pair[1].addr) {
            return Err(AxError::InvalidInput);
        }
    }
    Ok(segments)
}
