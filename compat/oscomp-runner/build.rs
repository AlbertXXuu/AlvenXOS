use std::{env, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(rv64_glibc_unwinder)");
    if env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("riscv64") {
        return;
    }
    println!("cargo:rerun-if-changed=../vendor/musl/build-riscv64.sh");
    println!("cargo:rerun-if-changed=../vendor/musl/musl-1.2.5.tar.gz");
    println!("cargo:rerun-if-env-changed=RISCV64_CROSS_COMPILE");
    let status = Command::new("bash")
        .arg("../vendor/musl/build-riscv64.sh")
        .arg(env::var_os("OUT_DIR").expect("Cargo must set OUT_DIR"))
        .status()
        .expect("could not invoke the guest musl build");
    assert!(status.success(), "failed to build the RV64 musl interpreter");
    println!("cargo:rerun-if-changed=../vendor/libgcc/prepare-riscv64.sh");
    println!("cargo:rerun-if-env-changed=RV64_GLIBC_LIBGCC");
    let status = Command::new("bash")
        .arg("../vendor/libgcc/prepare-riscv64.sh")
        .arg(env::var_os("OUT_DIR").expect("Cargo must set OUT_DIR"))
        .status()
        .expect("could not inspect the guest unwinder");
    assert!(status.success(), "could not prepare the RV64 glibc unwinder");
}
