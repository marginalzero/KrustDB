//! rustc's cdylib export list includes these Rust-owned symbols on ELF, Mach-O
//! and PE. A tail branch leaves all argument registers and the caller's stack
//! intact. Only the C implementation interprets varargs or the platform va_list.
use core::arch::naked_asm;

macro_rules! export {
    ($entry:ident, $symbol:literal, $target:ident) => {
        unsafe extern "C" { fn $target(); }
        #[unsafe(export_name = $symbol)]
        #[unsafe(naked)]
        unsafe extern "C" fn $entry() {
            #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
            naked_asm!("jmp {}", sym $target);
            #[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
            naked_asm!("b {}", sym $target);
            #[cfg(any(target_arch = "riscv32", target_arch = "riscv64"))]
            naked_asm!("tail {}", sym $target);
        }
    };
}

export!(evaluate, "k", krustdb_c_k);
export!(evaluate_va, "vak", krustdb_c_vak);
export!(new_list, "knk", krustdb_c_knk);
export!(new_list_va, "vaknk", krustdb_c_vaknk);
