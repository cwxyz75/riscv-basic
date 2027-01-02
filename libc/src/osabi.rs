//! The `os_*` calls (DL6, `libos/symbols.txt`, `include/os.h`): what a program needs from the library and POSIX has no call for. A call here answers a
//! status (0: done); everything else a program does, it does through the C calls, over the one descriptor table.

use core::ffi::c_int;

/// The longest message [`os_panic`] and [`os_debug_print`] read.
const MESSAGE_MAX: usize = 1024;

/// # Safety
/// `text` is null, or readable for `len` bytes.
unsafe fn message<'a>(text: *const u8, len: usize) -> &'a [u8] {
    if text.is_null() {
        return &[];
    }
    // SAFETY: as this function's contract says.
    unsafe { core::slice::from_raw_parts(text, len.min(MESSAGE_MAX)) }
}

/// A panic of a program that has its own handler: print `##PANIC user program: <text>` and the `##TRACE` line, and exit with status 101. The text is cut at
/// [`MESSAGE_MAX`] bytes, and at its first byte that is not UTF-8.
///
/// # Safety
/// `text` is null, or readable for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn os_panic(text: *const u8, len: usize) -> ! {
    // SAFETY: as this function's contract says.
    let text = unsafe { message(text, len) };
    let text = match core::str::from_utf8(text) {
        Ok(t) => t,
        Err(e) => core::str::from_utf8(&text[..e.valid_up_to()]).unwrap_or(""),
    };
    rt::die(format_args!("{text}"))
}

/// Write `len` bytes to the kernel's debug output. 0, or a status (negative): more than [`MESSAGE_MAX`] bytes are refused (`InvalidArgs`), as is a program
/// that was given no debug resource.
///
/// # Safety
/// `text` is null, or readable for `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn os_debug_print(text: *const u8, len: usize) -> c_int {
    if len > MESSAGE_MAX {
        return rt::abi::status::Status::InvalidArgs as c_int;
    }
    // SAFETY: as this function's contract says.
    rt::sys::debug_write(unsafe { message(text, len) }).status as c_int
}
