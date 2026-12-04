//! 双架构构建时能力探测（capability cfg）。
//!
//! 为什么需要它：内核里区分架构的地方有两类，`cfg` 的写法应该不同。
//!
//! * **能力**（capability）——"这套代码有没有用户态陷入/外部中断控制器"。
//!   它决定架构无关的代码（`fork`/`clone`/`execve`/`read(0,...)`）走哪条分支，
//!   在源码里应该读出意图而不是架构名。以前这里写的是
//!   `#[cfg(any(target_arch = "riscv64", target_arch = "loongarch64"))]`，
//!   一共 13 处、散落在 5 个文件里，每加一个架构都要回来找一遍（漏一处就
//!   退化成运行时报错——本次 `fork()` 里 `trap_return()` 被
//!   `#[cfg(target_arch = "riscv64")]` 挡住，龙芯上 fork 的子进程直接走
//!   fallback 退出，就是这类漏网）。
//! * **身份**（identity）——"这段汇编/这组 CSR 属于哪个架构"。
//!   这类判断留在原地的 `#[cfg(target_arch = "...")]`，没有别名可替代：
//!   它本来就是架构层内部的实现细节。
//!
//! 这里只发能力 cfg：
//!
//! | cfg                | 含义                                             |
//! |--------------------|--------------------------------------------------|
//! | `has_user_trap`    | 有完整的用户态陷入/返回实现（PLV3 ↔ PLV0 或 U ↔ S）|
//! | `has_external_irq` | 有外部中断控制器 + 能收到串口接收中断             |
//!
//! 用法约定见 `src/arch_contract.rs` 与 `docs/dual-arch.md`。

fn main() {
    // 让 `unexpected_cfgs` lint 认识这些自定义 cfg（Rust 1.80+ 要求显式声明）。
    for name in ["has_user_trap", "has_external_irq"] {
        println!("cargo::rustc-check-cfg=cfg({name})");
    }
    // 只有本文件变化才需要重跑；架构/平台信息本来就通过环境变量传入。
    println!("cargo::rerun-if-changed=build.rs");

    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    match arch.as_str() {
        // RISC-V: S 态陷入 + PLIC 外部中断（UART0 RX）。
        "riscv64" => {
            println!("cargo::rustc-cfg=has_user_trap");
            println!("cargo::rustc-cfg=has_external_irq");
        }
        // LoongArch64: 有完整陷入/返回；外部中断还没接管（`axplat` 的串口只
        // 实现了输出路径，`ECFG` 里只使能了时钟线），所以没有
        // `has_external_irq`。
        "loongarch64" => {
            println!("cargo::rustc-cfg=has_user_trap");
        }
        // 其它架构只保证能编译：`src/trap_stub.rs` 会顶上空实现。
        _ => {}
    }

    println!("cargo:rustc-check-cfg=cfg(rv64_glibc_unwinder)");
    if arch != "riscv64" {
        return;
    }
    println!("cargo:rerun-if-changed=../vendor/musl/build-riscv64.sh");
    println!("cargo:rerun-if-changed=../vendor/musl/musl-1.2.5.tar.gz");
    println!("cargo:rerun-if-changed=../vendor/musl/scheduler-abi.patch");
    println!("cargo:rerun-if-env-changed=RISCV64_CROSS_COMPILE");
    let status = std::process::Command::new("bash")
        .arg("../vendor/musl/build-riscv64.sh")
        .arg(std::env::var_os("OUT_DIR").expect("Cargo must set OUT_DIR"))
        .status()
        .expect("could not invoke the guest musl build");
    assert!(status.success(), "failed to build the RV64 musl interpreter");
    println!("cargo:rerun-if-changed=../vendor/libgcc/prepare-riscv64.sh");
    println!("cargo:rerun-if-env-changed=RV64_GLIBC_LIBGCC");
    let status = std::process::Command::new("bash")
        .arg("../vendor/libgcc/prepare-riscv64.sh")
        .arg(std::env::var_os("OUT_DIR").expect("Cargo must set OUT_DIR"))
        .status()
        .expect("could not inspect the guest unwinder");
    assert!(status.success(), "could not prepare the RV64 glibc unwinder");
}
