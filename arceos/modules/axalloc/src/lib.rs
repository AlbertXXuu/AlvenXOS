//! [ArceOS](https://github.com/arceos-org/arceos) global memory allocator.
//!
//! It provides [`GlobalAllocator`], which implements the trait
//! [`core::alloc::GlobalAlloc`]. A static global variable of type
//! [`GlobalAllocator`] is defined with the `#[global_allocator]` attribute, to
//! be registered as the standard library’s default allocator.

#![no_std]

#[macro_use]
extern crate log;
extern crate alloc;

mod page;

use axallocator::{
    AllocError, AllocResult, BaseAllocator, BitmapPageAllocator, ByteAllocator, PageAllocator,
};
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;
use kspin::SpinNoIrq;

const PAGE_SIZE: usize = 0x1000;
const MIN_HEAP_SIZE: usize = 0x8000; // 32 K

pub use page::GlobalPage;

cfg_if::cfg_if! {
    if #[cfg(feature = "slab")] {
        /// The default byte allocator.
        pub type DefaultByteAllocator = axallocator::SlabByteAllocator;
    } else if #[cfg(feature = "buddy")] {
        /// The default byte allocator.
        pub type DefaultByteAllocator = axallocator::BuddyByteAllocator;
    } else if #[cfg(feature = "tlsf")] {
        /// The default byte allocator.
        pub type DefaultByteAllocator = axallocator::TlsfByteAllocator;
    }
}

// ---------------------------------------------------------------------------
// Diagnostic: page-allocator frame ownership tracking.
//
// Every page handed out by the page allocator is recorded in a bitmap, and a
// page coming back is checked against it. A page that is freed twice (or freed
// without ever being allocated) would be handed out twice afterwards, so two
// unrelated objects -- e.g. two process fd tables -- would live in the same
// memory and silently corrupt each other.
//
// The bitmap is a plain static array: it never allocates, so the check still
// works after the heap has already been corrupted.
// ---------------------------------------------------------------------------
use core::sync::atomic::{AtomicUsize, Ordering};

const TRACK_MAX_PAGES: usize = 1 << 18; // 1 GiB / 4 KiB
const TRACK_WORDS: usize = TRACK_MAX_PAGES / 64;

static TRACK_BASE: AtomicUsize = AtomicUsize::new(0);
static TRACK_OWNED: SpinNoIrq<[u64; TRACK_WORDS]> = SpinNoIrq::new([0; TRACK_WORDS]);

fn track_range(vaddr: usize, num_pages: usize, owned: bool) {
    let base = TRACK_BASE.load(Ordering::Relaxed);
    if base == 0 || vaddr < base {
        return;
    }
    let first = (vaddr - base) / PAGE_SIZE;
    if first >= TRACK_MAX_PAGES {
        return;
    }
    let mut bits = TRACK_OWNED.lock();
    for i in 0..num_pages {
        let idx = first + i;
        if idx >= TRACK_MAX_PAGES {
            break;
        }
        let (w, b) = (idx / 64, 1u64 << (idx % 64));
        if owned {
            if bits[w] & b != 0 {
                error!("page {:#x} allocated twice", base + idx * PAGE_SIZE);
            }
            bits[w] |= b;
        } else {
            if bits[w] & b == 0 {
                error!(
                    "page {:#x} freed while NOT allocated -- double free",
                    base + idx * PAGE_SIZE
                );
            }
            bits[w] &= !b;
        }
    }
}

const MAX_POOLS: usize = 128;

static POOL_COUNT: AtomicUsize = AtomicUsize::new(0);
static POOLS: SpinNoIrq<[(usize, usize); MAX_POOLS]> = SpinNoIrq::new([(0, 0); MAX_POOLS]);

/// Records a region handed to the byte allocator, reporting any overlap with a
/// region it already owns.
///
/// An overlap here is fatal: the same bytes would be handed out to two
/// unrelated objects, and whichever writes last silently corrupts the other
/// one.
fn track_pool(start: usize, size: usize) {
    let mut pools = POOLS.lock();
    let n = POOL_COUNT.load(Ordering::Relaxed).min(MAX_POOLS);
    for i in 0..n {
        let (s, e) = pools[i];
        if start < e && s < start + size {
            error!(
                "heap pool overlap: new [{:#x}, {:#x}) overlaps [{:#x}, {:#x})",
                start,
                start + size,
                s,
                e
            );
        }
    }
    if n < MAX_POOLS {
        pools[n] = (start, start + size);
        POOL_COUNT.store(n + 1, Ordering::Relaxed);
    }
}

/// The global allocator used by ArceOS.
///
/// It combines a [`ByteAllocator`] and a [`PageAllocator`] into a simple
/// two-level allocator: firstly tries allocate from the byte allocator, if
/// there is no memory, asks the page allocator for more memory and adds it to
/// the byte allocator.
///
/// Currently, [`TlsfByteAllocator`] is used as the byte allocator, while
/// [`BitmapPageAllocator`] is used as the page allocator.
///
/// [`TlsfByteAllocator`]: axallocator::TlsfByteAllocator
pub struct GlobalAllocator {
    balloc: SpinNoIrq<DefaultByteAllocator>,
    palloc: SpinNoIrq<BitmapPageAllocator<PAGE_SIZE>>,
}

impl GlobalAllocator {
    /// Creates an empty [`GlobalAllocator`].
    pub const fn new() -> Self {
        Self {
            balloc: SpinNoIrq::new(DefaultByteAllocator::new()),
            palloc: SpinNoIrq::new(BitmapPageAllocator::new()),
        }
    }

    /// Returns the name of the allocator.
    pub const fn name(&self) -> &'static str {
        cfg_if::cfg_if! {
            if #[cfg(feature = "slab")] {
                "slab"
            } else if #[cfg(feature = "buddy")] {
                "buddy"
            } else if #[cfg(feature = "tlsf")] {
                "TLSF"
            }
        }
    }

    /// Initializes the allocator with the given region.
    ///
    /// It firstly adds the whole region to the page allocator, then allocates
    /// a small region (32 KB) to initialize the byte allocator. Therefore,
    /// the given region must be larger than 32 KB.
    pub fn init(&self, start_vaddr: usize, size: usize) {
        assert!(size > MIN_HEAP_SIZE);
        let init_heap_size = MIN_HEAP_SIZE;
        self.palloc.lock().init(start_vaddr, size);
        TRACK_BASE.store(start_vaddr, Ordering::Relaxed);
        let heap_ptr = self
            .alloc_pages(init_heap_size / PAGE_SIZE, PAGE_SIZE)
            .unwrap();
        self.balloc.lock().init(heap_ptr, init_heap_size);
        track_pool(heap_ptr, init_heap_size);
    }

    /// Add the given region to the allocator.
    ///
    /// It will add the whole region to the byte allocator.
    pub fn add_memory(&self, start_vaddr: usize, size: usize) -> AllocResult {
        self.balloc.lock().add_memory(start_vaddr, size)
    }

    /// Allocate arbitrary number of bytes. Returns the left bound of the
    /// allocated region.
    ///
    /// It firstly tries to allocate from the byte allocator. If there is no
    /// memory, it asks the page allocator for more memory and adds it to the
    /// byte allocator.
    pub fn alloc(&self, layout: Layout) -> AllocResult<NonNull<u8>> {
        // simple two-level allocator: if no heap memory, allocate from the page allocator.
        let mut balloc = self.balloc.lock();
        loop {
            if let Ok(ptr) = balloc.alloc(layout) {
                return Ok(ptr);
            } else {
                let request = layout.size().max(layout.align());
                let mut expand_size = balloc
                    .total_bytes()
                    .max(request)
                    .checked_next_power_of_two()
                    .ok_or(AllocError::NoMemory)?
                    .max(PAGE_SIZE);
                // A fragmented page pool can have room for this allocation
                // even when it cannot supply the preferred heap expansion.
                // Keep room for alignment and byte-allocator metadata.
                let min_expand_size = request.saturating_mul(2).max(PAGE_SIZE);
                let heap_ptr = loop {
                    match self.alloc_pages(expand_size / PAGE_SIZE, PAGE_SIZE) {
                        Ok(ptr) => break ptr,
                        Err(AllocError::NoMemory) if expand_size / 2 >= min_expand_size => {
                            expand_size /= 2;
                        }
                        Err(err) => return Err(err),
                    }
                };
                debug!(
                    "expand heap memory: [{:#x}, {:#x})",
                    heap_ptr,
                    heap_ptr + expand_size
                );
                balloc.add_memory(heap_ptr, expand_size)?;
                track_pool(heap_ptr, expand_size);
            }
        }
    }

    /// Gives back the allocated region to the byte allocator.
    ///
    /// The region should be allocated by [`alloc`], and `align_pow2` should be
    /// the same as the one used in [`alloc`]. Otherwise, the behavior is
    /// undefined.
    ///
    /// [`alloc`]: GlobalAllocator::alloc
    pub fn dealloc(&self, pos: NonNull<u8>, layout: Layout) {
        self.balloc.lock().dealloc(pos, layout)
    }

    /// Allocates contiguous pages.
    ///
    /// It allocates `num_pages` pages from the page allocator.
    ///
    /// `align_pow2` must be a power of 2, and the returned region bound will be
    /// aligned to it.
    pub fn alloc_pages(&self, num_pages: usize, align_pow2: usize) -> AllocResult<usize> {
        let vaddr = self.palloc.lock().alloc_pages(num_pages, align_pow2)?;
        track_range(vaddr, num_pages, true);
        Ok(vaddr)
    }

    /// Allocates contiguous pages starting from the given address.
    ///
    /// It allocates `num_pages` pages from the page allocator starting from the
    /// given address.
    ///
    /// `align_pow2` must be a power of 2, and the returned region bound will be
    /// aligned to it.
    pub fn alloc_pages_at(
        &self,
        start: usize,
        num_pages: usize,
        align_pow2: usize,
    ) -> AllocResult<usize> {
        let vaddr = self
            .palloc
            .lock()
            .alloc_pages_at(start, num_pages, align_pow2)?;
        track_range(vaddr, num_pages, true);
        Ok(vaddr)
    }

    /// Gives back the allocated pages starts from `pos` to the page allocator.
    ///
    /// The pages should be allocated by [`alloc_pages`], and `align_pow2`
    /// should be the same as the one used in [`alloc_pages`]. Otherwise, the
    /// behavior is undefined.
    ///
    /// [`alloc_pages`]: GlobalAllocator::alloc_pages
    pub fn dealloc_pages(&self, pos: usize, num_pages: usize) {
        track_range(pos, num_pages, false);
        self.palloc.lock().dealloc_pages(pos, num_pages)
    }

    /// Returns the number of allocated bytes in the byte allocator.
    pub fn used_bytes(&self) -> usize {
        self.balloc.lock().used_bytes()
    }

    /// Returns the number of available bytes in the byte allocator.
    pub fn available_bytes(&self) -> usize {
        self.balloc.lock().available_bytes()
    }

    /// Managed physical RAM and free physical RAM in bytes, from one snapshot.
    /// The kernel heap is carved out of this pool and already counts as used.
    pub fn managed_memory(&self) -> (usize, usize) {
        let pool = self.palloc.lock();
        let free = pool.available_pages();
        ((pool.used_pages() + free) * PAGE_SIZE, free * PAGE_SIZE)
    }

    /// Returns the number of allocated pages in the page allocator.
    pub fn used_pages(&self) -> usize {
        self.palloc.lock().used_pages()
    }

    /// Returns the number of available pages in the page allocator.
    pub fn available_pages(&self) -> usize {
        self.palloc.lock().available_pages()
    }
}

unsafe impl GlobalAlloc for GlobalAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // Let fallible collections return TryReserveError to their caller.
        // Infallible Rust allocations invoke their own allocation error handler.
        GlobalAllocator::alloc(self, layout)
            .map(NonNull::as_ptr)
            .unwrap_or(core::ptr::null_mut())
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        GlobalAllocator::dealloc(self, NonNull::new(ptr).expect("dealloc null ptr"), layout)
    }
}

#[cfg_attr(all(target_os = "none", not(test)), global_allocator)]
static GLOBAL_ALLOCATOR: GlobalAllocator = GlobalAllocator::new();

/// Returns the reference to the global allocator.
pub fn global_allocator() -> &'static GlobalAllocator {
    &GLOBAL_ALLOCATOR
}

/// Initializes the global allocator with the given memory region.
///
/// Note that the memory region bounds are just numbers, and the allocator
/// does not actually access the region. Users should ensure that the region
/// is valid and not being used by others, so that the allocated memory is also
/// valid.
///
/// This function should be called only once, and before any allocation.
pub fn global_init(start_vaddr: usize, size: usize) {
    debug!(
        "initialize global allocator at: [{:#x}, {:#x})",
        start_vaddr,
        start_vaddr + size
    );
    GLOBAL_ALLOCATOR.init(start_vaddr, size);
}

/// Add the given memory region to the global allocator.
///
/// Users should ensure that the region is valid and not being used by others,
/// so that the allocated memory is also valid.
///
/// It's similar to [`global_init`], but can be called multiple times.
pub fn global_add_memory(start_vaddr: usize, size: usize) -> AllocResult {
    debug!(
        "add a memory region to global allocator: [{:#x}, {:#x})",
        start_vaddr,
        start_vaddr + size
    );
    GLOBAL_ALLOCATOR.add_memory(start_vaddr, size)
}
