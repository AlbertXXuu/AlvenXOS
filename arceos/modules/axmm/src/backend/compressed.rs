//! Bounded compression for private anonymous pages.

use alloc::{collections::BTreeMap, sync::Arc};
use memory_addr::{MemoryAddr, PAGE_SIZE_4K, VirtAddr, VirtAddrRange};

pub(crate) type CompressedPage = Arc<[u8]>;

const CHUNK_SIZE: usize = 2 * 1024 * 1024;
type Chunk = BTreeMap<VirtAddr, CompressedPage>;

/// Fork shares complete chunks of the index. Editing a shared chunk copies
/// at most 512 entries and leaves their immutable compressed bytes shared.
#[derive(Default)]
pub(crate) struct CompressedPages {
    chunks: BTreeMap<VirtAddr, Arc<Chunk>>,
}

impl CompressedPages {
    pub(crate) fn in_range(&self, range: VirtAddrRange) -> impl Iterator<Item = VirtAddr> + '_ {
        self.chunks.range(range.start.align_down(CHUNK_SIZE)..range.end)
            .flat_map(move |(_, chunk)| chunk.range(range.start..range.end).map(|(&address, _)| address))
    }

    pub(crate) fn get(&self, page: VirtAddr) -> Option<&CompressedPage> {
        self.chunks.get(&page.align_down(CHUNK_SIZE))?.get(&page)
    }

    pub(crate) fn insert(&mut self, page: VirtAddr, data: CompressedPage) {
        let chunk = self.chunks.entry(page.align_down(CHUNK_SIZE)).or_default();
        Arc::make_mut(chunk).insert(page, data);
    }

    pub(crate) fn inherit(&mut self, parent: &Self, range: VirtAddrRange) {
        for (&base, chunk) in parent.chunks.range(range.start.align_down(CHUNK_SIZE)..range.end) {
            if range.start <= base && base + CHUNK_SIZE <= range.end {
                if let alloc::collections::btree_map::Entry::Vacant(entry) = self.chunks.entry(base) {
                    entry.insert(chunk.clone());
                    continue;
                }
            }
            for (&page, data) in chunk.range(range.start..range.end) {
                self.insert(page, data.clone());
            }
        }
    }

    pub(crate) fn remove_range(&mut self, range: VirtAddrRange) {
        let mut next = range.start.align_down(CHUNK_SIZE);
        while let Some((&base, chunk)) = self.chunks.range_mut(next..range.end).next() {
            next = base + CHUNK_SIZE;
            if range.start <= base && next <= range.end {
                self.chunks.remove(&base);
                continue;
            }
            if chunk.range(range.start..range.end).next().is_some() {
                Arc::make_mut(chunk).retain(|&page, _| !range.contains(page));
                if chunk.is_empty() {
                    self.chunks.remove(&base);
                }
            }
            if next >= range.end {
                break;
            }
        }
    }

    pub(crate) fn remove(&mut self, page: VirtAddr) {
        let base = page.align_down(CHUNK_SIZE);
        let Some(chunk) = self.chunks.get_mut(&base) else {
            return;
        };
        if chunk.len() == 1 {
            if chunk.contains_key(&page) {
                self.chunks.remove(&base);
            }
        } else {
            Arc::make_mut(chunk).remove(&page);
        }
    }

    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
    }
}

// Leave room for the allocation and index overhead by requiring at least
// a fourfold reduction in the encoded bytes.
const MAX_PACKED: usize = PAGE_SIZE_4K / 4;
const WORD_BYTES: usize = 8;
const BITMAP_BYTES: usize = PAGE_SIZE_4K / WORD_BYTES / 8;
const RUNS: u8 = 0;
const SPARSE_WORDS: u8 = 1;

pub(crate) fn compress(page: &[u8; PAGE_SIZE_4K]) -> Option<CompressedPage> {
    let mut packed = [0; MAX_PACKED];
    let runs_len = encode_runs(page, &mut packed);
    let sparse_header = 1 + BITMAP_BYTES;
    if runs_len.is_some_and(|len| len <= sparse_header) {
        return runs_len.map(|len| Arc::from(&packed[..len]));
    }

    let sparse_len = sparse_header
        + page.chunks_exact(WORD_BYTES).filter(|word| !word.iter().all(|&b| b == 0)).count()
            * WORD_BYTES;
    if sparse_len <= MAX_PACKED && runs_len.is_none_or(|len| sparse_len < len) {
        packed[0] = SPARSE_WORDS;
        packed[1..sparse_header].fill(0);
        let mut offset = sparse_header;
        for (index, word) in page.chunks_exact(WORD_BYTES).enumerate() {
            if word.iter().all(|&b| b == 0) {
                continue;
            }
            packed[1 + index / 8] |= 1 << (index % 8);
            packed[offset..offset + WORD_BYTES].copy_from_slice(word);
            offset += WORD_BYTES;
        }
        Some(Arc::from(&packed[..sparse_len]))
    } else {
        runs_len.map(|len| Arc::from(&packed[..len]))
    }
}

fn encode_runs(page: &[u8; PAGE_SIZE_4K], out: &mut [u8; MAX_PACKED]) -> Option<usize> {
    out[0] = RUNS;
    let mut input = 0;
    let mut output = 1;
    while input < page.len() {
        let run = out.get_mut(output..output + 3)?;
        let byte = page[input];
        let mut end = input + 1;
        while end < page.len() && page[end] == byte {
            end += 1;
        }
        run[..2].copy_from_slice(&((end - input) as u16).to_le_bytes());
        run[2] = byte;
        output += run.len();
        input = end;
    }
    Some(output)
}

/// Expands data produced by `compress` into an entire page.
pub(crate) fn decompress(packed: &CompressedPage, out: &mut [u8; PAGE_SIZE_4K]) {
    match packed[0] {
        RUNS => {
            let mut offset = 0;
            for run in packed[1..].chunks_exact(3) {
                let end = offset + u16::from_le_bytes([run[0], run[1]]) as usize;
                out[offset..end].fill(run[2]);
                offset = end;
            }
        }
        SPARSE_WORDS => {
            let mut offset = 1 + BITMAP_BYTES;
            for (index, word) in out.chunks_exact_mut(WORD_BYTES).enumerate() {
                if packed[1 + index / 8] & (1 << (index % 8)) != 0 {
                    word.copy_from_slice(&packed[offset..offset + WORD_BYTES]);
                    offset += WORD_BYTES;
                } else {
                    word.fill(0);
                }
            }
        }
        _ => unreachable!("unknown encoding for a kernel-owned page"),
    }
}

/// Copies bytes for a kernel reader without changing the page's residency.
#[inline(never)]
pub(crate) fn read(packed: &CompressedPage, offset: usize, dest: &mut [u8]) {
    let mut page = [0; PAGE_SIZE_4K];
    decompress(packed, &mut page);
    dest.copy_from_slice(&page[offset..offset + dest.len()]);
}
