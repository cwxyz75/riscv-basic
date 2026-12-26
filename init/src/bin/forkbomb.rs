//! `forkbomb`: a small C program (`libc/tests/c/forkbomb.c`) that forks until it is refused and says how many forks worked and why the next did not. The suite's fork-bomb
//! tests run it instead of `ctest fork bomb`, so that what a child costs is the machine's and not the size of `ctest`. Without a RISC-V C compiler this is a stub that exits 99.
#![no_std]
#![no_main]

#[cfg(have_c)]
#[no_mangle]
pub fn app_main() -> i32 {
    oslibc::run_main()
}

#[cfg(not(have_c))]
#[no_mangle]
pub fn app_main() -> i32 {
    // (a reference to `rt` keeps its runtime and panic handler linked into the stub)
    let _ = rt::sys::clock_get();
    99
}
