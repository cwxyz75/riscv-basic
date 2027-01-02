//! `libos.so` (DL6, OD423): the one shared object of user space, `rt` and the C library built as a static archive here and linked by
//! `scripts/build_libos.py` with the version script made from `symbols.txt`, which is the list of everything it exports.
#![no_std]

// (linked in whole: the exports are their `#[no_mangle]` functions; `rt` also brings the entry, `_start`, the panic handler, the heap and the ABI note)
extern crate oslibc;
extern crate rt;
// (DL8: the system surface, `LIBOS_SYSTEM`)
extern crate rtcore;

mod dl;
mod loader;
mod map;

/// What `rt`'s entry calls. The library is a program's interpreter: it loads the program it was started for (DL1).
#[no_mangle]
extern "C" fn app_main() -> i32 {
    loader::run()
}
