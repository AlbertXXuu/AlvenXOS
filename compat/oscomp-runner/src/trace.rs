//! 阶段 0：执行流可观测性（trap / 系统调用 / 进程生命周期 / 任务切换）。
//!
//! 这里提供一个**全局**的跟踪日志开关，输出走 `println!`（同步串口），
//! 因此不受 `axlog` 编译期日志等级（`LOG=warn` 等）的影响。
//! 所有输出都带 `[TRACE]` 前缀，方便从串口日志里过滤：
//!
//! ```text
//! [TRACE] trap: pid1 scause=0x8 stval=0x0 sepc=0x100d4
//! [TRACE] syscall: pid1 nr=64 args=[0x1,0x...]
//! [TRACE] fork: parent=1 child=2
//! [TRACE] exit: pid2 tid=2 code=0
//! [TRACE] wait4: pid1 waiting child=2 options=0x0
//! [TRACE] switch: pid1 -> pid2
//! [TRACE] resume: pid1
//! ```
//!
//! 关闭方式（任选其一）：
//! - 编译期：把 [`VERBOSE_DEFAULT`] 改成 `false`，整份跟踪日志默认静音；
//! - 运行期：调用 [`set_verbose`]`(false)`，例如在某次测试开始前关闭；
//! - 只改输出：`grep -a '\[TRACE\]'` 过滤串口日志。

use core::sync::atomic::{AtomicBool, Ordering};

/// 编译期默认开关：`false` 则整份跟踪日志默认静音（仍可在运行期打开）。
pub const VERBOSE_DEFAULT: bool = true;

/// 全局运行期开关（`VERBOSE`）。
pub static VERBOSE: AtomicBool = AtomicBool::new(VERBOSE_DEFAULT);

/// 查询跟踪日志是否打开。
#[inline]
pub fn verbose() -> bool {
    VERBOSE.load(Ordering::Relaxed)
}

/// 打开/关闭跟踪日志。
pub fn set_verbose(on: bool) {
    VERBOSE.store(on, Ordering::Relaxed);
}

/// `[TRACE]` 前缀的日志宏，只在 [`verbose()`] 为真时输出。
///
/// 用法与 `println!` 相同：`trace_log!("switch: {} -> {}", a, b);`
#[macro_export]
macro_rules! trace_log {
    ($($arg:tt)*) => {
        if $crate::trace::verbose() {
            // Trap and task-switch hooks cannot take the stdio task mutex.
            let _ = axlog::print_fmt(format_args!("[TRACE] {}\n", format_args!($($arg)*)));
        }
    };
}
