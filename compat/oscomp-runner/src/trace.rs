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

/// A [`core::fmt::Write`] sink that pushes bytes straight to the console.
///
/// It stages bytes in a small stack buffer and flushes with
/// `axhal::console::write_bytes()` (whose internal lock is a `SpinNoIrq`, i.e.
/// IRQs and preemption are disabled while it is held).
struct ConsoleSink {
    buf: [u8; 128],
    len: usize,
}

impl ConsoleSink {
    #[inline]
    fn flush(&mut self) {
        if self.len != 0 {
            axhal::console::write_bytes(&self.buf[..self.len]);
            self.len = 0;
        }
    }
}

impl core::fmt::Write for ConsoleSink {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for &b in s.as_bytes() {
            if self.len == self.buf.len() {
                self.flush();
            }
            self.buf[self.len] = b;
            self.len += 1;
        }
        Ok(())
    }
}

/// Write a `[TRACE]` message **without** taking `axstd`'s stdout lock.
///
/// `println!` goes through `axstd::io::stdout()`, a **sleeping** mutex. That is
/// unsafe for diagnostics printed from a context that can re-enter the print
/// path, in particular the task-switch hook: `println!` briefly disables
/// preemption while writing to the UART, so a timer tick landing in that window
/// reschedules on the `SpinNoIrq` release -- *while the outgoing task still
/// holds the stdout mutex*. `log_task_switch()` then prints, i.e. the **same
/// task** locks the stdout mutex again, and `RawMutex::lock()` trips
/// `assert!(owner_id != current_id)`:
///
/// ```text
/// assertion failed: Thread(6) tried to acquire mutex it already owns.
/// ```
///
/// Tracing only needs to get the bytes out, not to be serialized with the rest
/// of the output, so this helper writes the console directly. It is safe to
/// call from the scheduler, the trap handler, and the timer ISR.
pub fn raw_write(args: core::fmt::Arguments<'_>) {
    let mut sink = ConsoleSink {
        buf: [0; 128],
        len: 0,
    };
    let _ = core::fmt::write(&mut sink, args);
    sink.flush();
}

/// `[TRACE]` 前缀的日志宏，只在 [`verbose()`] 为真时输出。
///
/// 用法与 `println!` 相同：`trace_log!("switch: {} -> {}", a, b);`
///
/// 输出走 [`raw_write()`]（直写串口）而不是 `println!`：调度器钩子、trap
/// 处理器都可能在被"打印过程本身"打断的上下文里执行，重入 stdout 的睡眠锁
/// 会导致 panic（详见 [`raw_write()`] 的说明）。
#[macro_export]
macro_rules! trace_log {
    ($($arg:tt)*) => {
        if $crate::trace::verbose() {
            $crate::trace::raw_write(format_args!("[TRACE] {}\n", format_args!($($arg)*)));
        }
    };
}
