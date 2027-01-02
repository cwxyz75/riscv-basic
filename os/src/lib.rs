//! What a program written in Rust uses of `libos.so` (DL6, OD423): the C ABI ([`ffi`], checked against `libos/symbols.txt` and against the library's own
//! signatures by `scripts/check_os.py`) and safe types over it. Every call is the C call of the same name, over the one descriptor table and working
//! directory, so signals, cancellation and `SIGPIPE` are what they are for a C program, and a failed call is its `errno`. A program names its body with
//! [`entry!`] and depends on this crate alone: it sees no protocol and no handle.
//!
//! Standard streams are descriptors 0 to 2 ([`stdin`], [`stdout`], [`stderr`]); nothing here names one by a role. Nothing here allocates without being able
//! to say no: what is owned is a `falloc` container.
#![no_std]

pub mod pure;

#[cfg(target_os = "riscv-os")]
pub mod ffi;
#[cfg(target_os = "riscv-os")]
mod net;
#[cfg(target_os = "riscv-os")]
mod sys;
#[cfg(target_os = "riscv-os")]
pub use net::*;
#[cfg(target_os = "riscv-os")]
pub use sys::*;

// (the library itself, whose exports `ffi` declares; `rt` for the entry, the heap and the panic handler)
#[cfg(all(target_os = "riscv-os", feature = "static"))]
extern crate oslibc;
#[cfg(all(target_os = "riscv-os", feature = "static"))]
extern crate rt;

#[cfg(all(target_os = "riscv-os", not(feature = "static")))]
mod dynamic;

/// The program's body: `os::entry!(run)`, where `fn run(args: os::Args) -> i32` answers the exit status. The library's start
/// (`__libos_start_main`) has set the process up when it runs, and runs the `atexit` handlers and flushes the streams after it.
#[cfg(target_os = "riscv-os")]
#[macro_export]
macro_rules! entry {
    ($run:path) => {
        unsafe extern "C" fn __os_main(
            argc: core::ffi::c_int,
            argv: *mut *mut core::ffi::c_char,
            _envp: *mut *mut core::ffi::c_char,
        ) -> core::ffi::c_int {
            let run: fn($crate::Args) -> i32 = $run;
            // SAFETY: the start's own `argc` and `argv`.
            run(unsafe { $crate::Args::from_raw(argc, argv) })
        }
        $crate::__start!(__os_main);
    };
}

/// (static: `rt`'s `_start` runs first and calls `app_main`)
#[cfg(all(target_os = "riscv-os", feature = "static"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __start {
    ($main:ident) => {
        #[no_mangle]
        extern "Rust" fn app_main() -> i32 {
            // SAFETY: the program's one start, with its `main`.
            unsafe { $crate::ffi::__libos_start_main($main) }
        }
    };
}

/// (dynamic: the loader jumps to `_start`, which is the program's whole start-up code)
#[cfg(all(target_os = "riscv-os", not(feature = "static")))]
#[doc(hidden)]
#[macro_export]
macro_rules! __start {
    ($main:ident) => {
        core::arch::global_asm!(
            ".section .text._start,\"ax\",@progbits",
            ".globl _start",
            ".type _start, @function",
            "_start:",
            "li s0, 0", // (the end of every walk of frame records)
            "li ra, 0",
            "lla a0, {main}",
            "tail __libos_start_main",
            ".size _start, . - _start",
            main = sym $main,
        );
    };
}
