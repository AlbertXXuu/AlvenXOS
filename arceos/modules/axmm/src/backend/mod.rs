//! Memory mapping backends.

use ::alloc::{collections::BTreeSet, sync::Arc};
use axerrno::{AxError, AxResult};
use axhal::mem::phys_to_virt;
use axhal::paging::{MappingFlags, PageSize, PageTable};
use kspin::SpinNoIrq;
use memory_addr::{MemoryAddr, PAGE_SIZE_4K, PageIter4K, VirtAddr, VirtAddrRange};
use memory_set::MappingBackend;

mod alloc;
pub(crate) mod compressed;
mod linear;
mod shared;
mod zero;

pub(crate) use alloc::{alloc_frame, dealloc_frame, release_frame};
pub use shared::{PageQuota, SharedPages};
pub(crate) use zero::{materialize_zero_page, zero_frame};

/// A regular file could not back a permitted fault (EOF or filesystem quota).
#[derive(Debug)]
pub struct FileBusError;

/// Supplies the initial contents of a private demand-paged mapping.
pub trait PageSource: Send + Sync {
    /// Copy initial bytes into a zeroed portion of one page without I/O or allocation.
    fn copy_to(&self, start: VirtAddr, output: &mut [u8]);
}

/// Initial contents and sharing policy for an on-demand mapping.
#[derive(Clone)]
pub enum LazyBacking {
    /// Private anonymous zero-filled pages.
    Anonymous,
    /// Shared anonymous or file pages attached at any virtual address.
    Shared {
        frames: Arc<SharedPages>,
        base: VirtAddr,
        offset: usize,
        may_write: bool,
    },
    /// Private pages initialized by an immutable source shared across fork.
    Image(Arc<dyn PageSource>),
}

/// RISC-V requires R on a writable PTE, independent of the requested VMA flags.
pub(crate) fn arch_access_flags(mut flags: MappingFlags) -> MappingFlags {
    if cfg!(target_arch = "riscv64") && flags.contains(MappingFlags::WRITE) {
        flags |= MappingFlags::READ;
    }
    flags
}

/// Keep a PROT_NONE frame mapped for the kernel while denying user access.
pub(crate) fn pte_flags(flags: MappingFlags) -> MappingFlags {
    if flags == MappingFlags::USER {
        MappingFlags::READ
    } else {
        arch_access_flags(flags)
    }
}

/// File identity and byte offset at the original VMA base. Splits and fork
/// retain this record so a partial unmap cannot change the displayed offset.
#[derive(Clone)]
pub struct FileMapping {
    pub base: VirtAddr,
    pub offset: usize,
    pub device: (u32, u32),
    pub inode: u64,
    pub path: ::alloc::string::String,
    /// Keep the open file description alive through splits and fork.
    pub file_lifetime: Option<Arc<dyn Send + Sync>>,
}

/// A unified enum type for different memory mapping backends.
///
/// - **Linear**: used for linear mappings. The target physical frames are
///   contiguous and their addresses should be known when creating the mapping.
/// - **Alloc**: allocates physical frames when the mapping is created.
/// - **Lazy**: allocates physical frames when pages are first accessed.
#[derive(Clone)]
pub enum Backend {
    /// Linear mapping backend.
    ///
    /// The offset between the virtual address and the physical address is
    /// constant, which is specified by `pa_va_offset`. For example, the virtual
    /// address `vaddr` is mapped to the physical address `vaddr - pa_va_offset`.
    Linear {
        /// `vaddr - paddr`.
        pa_va_offset: usize,
    },
    /// Eager allocation mapping backend.
    Alloc { file: Option<Arc<FileMapping>> },
    /// On-demand allocation mapping backend.
    Lazy {
        /// Virtual pages that currently have a physical frame. Descriptors
        /// split by mprotect/munmap share this index within one address space.
        resident: Arc<SpinNoIrq<BTreeSet<VirtAddr>>>,
        file: Option<Arc<FileMapping>>,
        /// Page contents and ownership policy.
        backing: LazyBacking,
    },
}

impl MappingBackend for Backend {
    type Addr = VirtAddr;
    type Flags = MappingFlags;
    type PageTable = PageTable;
    fn map(&self, start: VirtAddr, size: usize, flags: MappingFlags, pt: &mut PageTable) -> bool {
        match *self {
            Self::Linear { pa_va_offset } => self.map_linear(start, size, flags, pt, pa_va_offset),
            Self::Alloc { .. } => self.map_alloc(start, size, pte_flags(flags), pt),
            Self::Lazy { .. } => true,
        }
    }

    fn unmap(&self, start: VirtAddr, size: usize, pt: &mut PageTable) -> bool {
        match self {
            Self::Linear { pa_va_offset } => self.unmap_linear(start, size, pt, *pa_va_offset),
            Self::Alloc { .. } => self.unmap_alloc(start, size, pt),
            Self::Lazy { resident, backing, .. } => {
                Self::unmap_lazy(start, size, pt, &mut resident.lock(), |page, frame| {
                    if let LazyBacking::Shared { frames, base, offset, .. } = backing {
                        frames.unmap_page(offset + (page - *base));
                    } else {
                        dealloc_frame(frame);
                    }
                })
            }
        }
    }

    fn protect(
        &self,
        start: Self::Addr,
        size: usize,
        new_flags: Self::Flags,
        page_table: &mut Self::PageTable,
    ) -> bool {
        let mut cursor = page_table.cursor();
        match self {
            Self::Linear { .. } => cursor.protect_region(start, size, new_flags).is_ok(),
            Self::Alloc { .. } => cursor.protect_region(start, size, pte_flags(new_flags)).is_ok(),
            Self::Lazy { resident, .. } => resident
                .lock()
                .range(start..start + size)
                .all(|&page| {
                    let mut flags = new_flags;
                    if flags.contains(MappingFlags::WRITE)
                        && cursor.query(page).is_ok_and(|(frame, _, _)| frame == zero_frame())
                    {
                        // Keep the zero frame read-only even if the area is writable.
                        flags.remove(MappingFlags::WRITE);
                    }
                    cursor.protect(page, pte_flags(flags)).is_ok()
                }),
        }
    }
}

impl Backend {
    /// Creates a demand-paged shared backend.
    pub fn new_shared(base: VirtAddr, frames: Arc<SharedPages>, offset: usize, may_write: bool) -> Self {
        Self::new_lazy(LazyBacking::Shared { frames, base, offset, may_write })
    }

    pub(crate) fn file(&self) -> Option<&Arc<FileMapping>> {
        match self {
            Self::Alloc { file } | Self::Lazy { file, .. } => file.as_ref(),
            Self::Linear { .. } => None,
        }
    }

    pub(crate) fn set_file(&mut self, origin: Option<Arc<FileMapping>>) {
        match self {
            Self::Alloc { file } | Self::Lazy { file, .. } => *file = origin,
            Self::Linear { .. } => {}
        }
    }

    /// Creates private demand pages from the original executable bytes.
    pub fn new_image(source: Arc<dyn PageSource>) -> Self {
        Self::new_lazy(LazyBacking::Image(source))
    }

    pub(crate) fn fork_lazy(&self) -> Self {
        let mut child = match self {
            Self::Lazy { backing, .. } => Self::new_lazy(backing.clone()),
            _ => Self::new_lazy(LazyBacking::Anonymous),
        };
        child.set_file(self.file().cloned());
        child
    }

    pub(crate) fn same_lazy_mapping(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Lazy { resident: left, .. }, Self::Lazy { resident: right, .. }) => {
                Arc::ptr_eq(left, right)
            }
            _ => false,
        }
    }

    pub(crate) fn validate_remap(&self, old_start: VirtAddr, new_size: usize) -> AxResult {
        match self {
            Self::Lazy { backing: LazyBacking::Anonymous, file: None, .. } => Ok(()),
            Self::Lazy { backing: LazyBacking::Shared { base, offset, .. }, .. } => offset
                .checked_add(old_start - *base)
                .and_then(|start| start.checked_add(new_size))
                .map(|_| ())
                .ok_or(AxError::NoMemory),
            _ => Err(AxError::OperationNotSupported),
        }
    }

    pub(crate) fn relocated(
        &self,
        old_start: VirtAddr,
        new_start: VirtAddr,
        new_size: usize,
    ) -> AxResult<Self> {
        self.validate_remap(old_start, new_size)?;
        let mut backend = match self {
            Self::Lazy { backing: LazyBacking::Shared { frames, base, offset, may_write }, .. } => {
                Self::new_shared(new_start, frames.clone(), offset + (old_start - *base), *may_write)
            }
            _ => Self::new_lazy(LazyBacking::Anonymous),
        };
        if let Some(file) = self.file() {
            let origin = FileMapping {
                base: new_start,
                offset: file.offset + (old_start - file.base),
                ..file.as_ref().clone()
            };
            backend.set_file(Some(Arc::new(origin)));
        }
        Ok(backend)
    }

    pub(crate) fn is_shared(&self) -> bool {
        matches!(self, Self::Lazy { backing: LazyBacking::Shared { .. }, .. })
    }

    pub(crate) fn read_unmapped(&self, start: VirtAddr, output: &mut [u8]) -> bool {
        match self {
            Self::Lazy { backing: LazyBacking::Shared { frames, base, offset, .. }, .. } => {
                return frames.read(offset + (start - *base), output);
            }
            Self::Lazy { backing: LazyBacking::Image(source), .. } => {
                output.fill(0);
                source.copy_to(start, output);
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn page_source(&self) -> Option<&dyn PageSource> {
        if let Self::Lazy { backing: LazyBacking::Image(source), .. } = self {
            Some(source.as_ref())
        } else {
            None
        }
    }

    pub(crate) fn for_each_resident(
        &self,
        range: VirtAddrRange,
        mut visit: impl FnMut(VirtAddr) -> AxResult,
    ) -> AxResult {
        match self {
            Self::Lazy { resident, .. } => {
                for &page in resident.lock().range(range.start..range.end) {
                    visit(page)?;
                }
            }
            Self::Alloc { .. } => {
                for page in PageIter4K::new(range.start, range.end).ok_or(AxError::InvalidInput)? {
                    visit(page)?;
                }
            }
            Self::Linear { .. } => return Err(AxError::InvalidInput),
        }
        Ok(())
    }

    pub(crate) fn record_resident(&self, vaddr: VirtAddr) {
        if let Self::Lazy { resident, .. } = self {
            resident.lock().insert(vaddr.align_down_4k());
        }
    }

    pub(crate) fn record_inherited_page(&self, page: VirtAddr) {
        if let Self::Lazy { backing: LazyBacking::Shared { frames, base, offset, .. }, .. } = self {
            frames.inherit_page(offset + (page - *base));
        }
        self.record_resident(page);
    }

    pub(crate) fn handle_page_fault(
        &self,
        vaddr: VirtAddr,
        orig_flags: MappingFlags,
        access: MappingFlags,
        page_table: &mut PageTable,
    ) -> Result<bool, FileBusError> {
        let Self::Lazy { backing, .. } = self else {
            return Ok(false);
        };
        let page = vaddr.align_down_4k();
        let flags = pte_flags(orig_flags);
        let mapped = match backing {
            LazyBacking::Shared { frames, base, offset, .. } => frames.map_page(page, offset + (page - *base), flags, page_table)?,
            LazyBacking::Image(source) => {
                let Some(frame) = alloc_frame(true) else {
                    return Ok(false);
                };
                // SAFETY: the freshly allocated frame is privately owned until mapped.
                let data = unsafe {
                    core::slice::from_raw_parts_mut(phys_to_virt(frame).as_mut_ptr(), PAGE_SIZE_4K)
                };
                source.copy_to(page, data);
                if page_table.cursor().map(page, frame, PageSize::Size4K, flags).is_err() {
                    dealloc_frame(frame);
                    return Ok(false);
                }
                true
            }
            LazyBacking::Anonymous if access.contains(MappingFlags::WRITE) => {
                if page_table.query(page).is_ok_and(|(frame, _, _)| frame == zero_frame()) {
                    // The virtual page is already in the resident index.
                    return Ok(materialize_zero_page(page, flags, page_table));
                }
                alloc::map_zeroed_page(page, flags, page_table).is_some()
            }
            LazyBacking::Anonymous
                if flags.contains(MappingFlags::USER) && access.intersects(MappingFlags::READ | MappingFlags::EXECUTE) =>
            {
                page_table.cursor().map(
                    page,
                    zero_frame(),
                    PageSize::Size4K,
                    pte_flags(arch_access_flags(orig_flags) - MappingFlags::WRITE),
                ).is_ok()
            }
            LazyBacking::Anonymous => alloc::map_zeroed_page(page, flags, page_table).is_some(),
        };
        if mapped {
            self.record_resident(page);
        }
        Ok(mapped)
    }
}
