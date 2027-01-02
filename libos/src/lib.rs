//! `libos.so` (DL6, OD423): the one shared object of user space, `rt` and the C library built as a static archive here and linked by
//! `scripts/build_libos.py` with the version script made from `symbols.txt`, which is the list of everything it exports.
#![no_std]

// (linked in whole: the exports are their `#[no_mangle]` functions; `rt` also brings the entry, `_start`, the panic handler, the heap and the ABI note)
extern crate oslibc;
extern crate rt;

/// What `rt`'s entry calls. The library is a program's interpreter: started with no program to load, which is every start until the loader (DL1), it ends at
/// once with the status of a start that cannot be used.
#[no_mangle]
extern "C" fn app_main() -> i32 {
    rt::startup::EXIT_BAD_STARTUP
}
