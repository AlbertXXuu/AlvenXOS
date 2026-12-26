
//! Configuration constants for the oscomp-runner.
//!
//! These constants define the memory layout and system parameters
//! used by the trap handler, process manager, and other modules.

/// Trampoline virtual address.
///
/// This is the virtual address where the trap entry/exit code is mapped.
/// It must be the same in both kernel and user page tables so that
/// trap handling works during the address space switch.
///
/// On RISC-V, we use the address from the linker script's `strampoline`.
/// For simplicity, we use a fixed address that matches the typical
/// kernel layout.
// Sv39 user virtual address space ends at 2^38 (0x40_0000_0000).
// The trampoline must live in the last user page so that it is canonical.
pub const TRAMPOLINE: usize = 0x3F_FFFF_F000;

/// Kernel stack size for each task (64KB).
pub const KERNEL_STACK_SIZE: usize = 0x10000;

/// User stack size for each process (8MB).
pub const USER_STACK_SIZE: usize = 0x800_000;

/// Timer interrupt frequency (ticks per second).
pub const TICKS_PER_SEC: usize = 100;

/// Maximum number of processes.
pub const MAX_PROCESS_NUM: usize = 256;

/// Maximum path length for file operations.
pub const MAX_PATH_LEN: usize = 256;

/// Release shared by uname(2) and the installed ABI configuration.
pub const KERNEL_RELEASE: &str = "5.0.0";

pub fn abi_config() -> alloc::string::String {
    let eventfd = if cfg!(feature = "eventfd") { "CONFIG_EVENTFD=y" }
        else { "# CONFIG_EVENTFD is not set" };
    alloc::format!("# AlvenXOS lists only Linux ABI features mapped to this build\n{eventfd}\n")
}
