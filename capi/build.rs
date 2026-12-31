//! Compile the C variadic implementation with the compiler for Cargo's target.
use std::env;

fn main() {
    println!("cargo:rerun-if-changed=src/k.c");
    println!("cargo:rerun-if-changed=include/krustdb.h");
    println!("cargo:rustc-check-cfg=cfg(krustdb_variadic_tail)");
    let arch = env::var("CARGO_CFG_TARGET_ARCH").expect("Cargo provides the target architecture");
    let mut shim = cc::Build::new();
    if matches!(arch.as_str(), "x86" | "x86_64" | "arm" | "aarch64" | "riscv32" | "riscv64") {
        shim.define("KRUSTDB_C_SHIMS", None);
        println!("cargo:rustc-cfg=krustdb_variadic_tail");
    } else {
        for name in ["k", "vak", "knk", "vaknk"] {
            match env::var("CARGO_CFG_TARGET_OS").as_deref() {
                Ok("macos") => println!("cargo:rustc-cdylib-link-arg=-Wl,-exported_symbol,_{name}"),
                _ => println!("cargo:rustc-cdylib-link-arg=-Wl,--export-dynamic-symbol={name}"),
            }
        }
    }
    shim.file("src/k.c").compile("kshim");
}
