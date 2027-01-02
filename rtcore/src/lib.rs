//! The system surface of `libos.so` (DL8 8C): the definitions of `rt::system_surface!`, listed at `LIBOS_SYSTEM` in `libos/symbols.txt`
//! (`scripts/check_libos.py`: that node's names are exactly this crate's). The dynamic programs of the system set link `rt` statically and take from here
//! what the process has one of: the heap, the startup message, the mapping of the system library and the end on a panic. This crate does not depend on the
//! C library, so nothing here enters it: its signal thread and descriptor table are never made for such a program.
#![no_std]

use core::alloc::{GlobalAlloc, Layout};
use rt::heap::HEAP;
use rt::startup::Env;

/// # Safety
/// As `GlobalAlloc::alloc`: a size that is not 0. (An alignment that is none is refused.)
#[no_mangle]
pub unsafe extern "C" fn __libos_sys_alloc(size: usize, align: usize) -> *mut u8 {
    match Layout::from_size_align(size, align) {
        // SAFETY: the caller's contract.
        Ok(layout) => unsafe { HEAP.alloc(layout) },
        Err(_) => core::ptr::null_mut(),
    }
}

/// # Safety
/// As `GlobalAlloc::dealloc`: a block of this allocator, with the size and alignment it was made with.
#[no_mangle]
pub unsafe extern "C" fn __libos_sys_free(block: *mut u8, size: usize, align: usize) {
    if let Ok(layout) = Layout::from_size_align(size, align) {
        // SAFETY: the caller's contract.
        unsafe { HEAP.dealloc(block, layout) }
    }
}

/// # Safety
/// As `GlobalAlloc::realloc`.
#[no_mangle]
pub unsafe extern "C" fn __libos_sys_realloc(
    block: *mut u8,
    size: usize,
    align: usize,
    new_size: usize,
) -> *mut u8 {
    match Layout::from_size_align(size, align) {
        // SAFETY: the caller's contract.
        Ok(layout) => unsafe { HEAP.realloc(block, layout, new_size) },
        Err(_) => core::ptr::null_mut(),
    }
}

/// # Safety
/// `env` is room for `size` bytes, aligned as an `Env`.
#[no_mangle]
pub unsafe extern "C" fn __libos_sys_startup(env: *mut u8, size: usize) -> i32 {
    if size != size_of::<Env>() {
        return -1;
    }
    match rt::startup::take_held() {
        Some(held) => {
            // SAFETY: the caller's room, of the size just checked.
            unsafe { env.cast::<Env>().write(held) };
            0
        }
        None => 1,
    }
}

/// # Safety
/// `prefix` is readable for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn __libos_sys_namespace(prefix: *const u8, len: usize) -> u64 {
    // SAFETY: the caller's contract.
    let prefix = unsafe { core::slice::from_raw_parts(prefix, len) };
    rt::startup::held_namespace(prefix).unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn __libos_sys_libsys_base() -> usize {
    rt::library::base()
}

/// # Safety
/// `text` is readable for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn __libos_sys_panic(text: *const u8, len: usize) -> ! {
    // SAFETY: the caller's contract.
    let bytes = unsafe { core::slice::from_raw_parts(text, len) };
    let text = core::str::from_utf8(bytes).unwrap_or("(not utf-8)");
    rt::die(format_args!("{text}"))
}

// (the declarations the programs compile against are these definitions' signatures)
macro_rules! same_signature {
    ($($(#[$doc:meta])* fn $name:ident($($arg:ident: $ty:ty),*) $(-> $ret:ty)?;)*) => {
        $(const _: unsafe extern "C" fn($($ty),*) $(-> $ret)? = $name;)*
    };
}
rt::system_surface!(same_signature);
