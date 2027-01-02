//! What a dynamic program has of its own: its allocator (the library's heap) and its panic handler. (Statically, `rt` brings both.)

use core::alloc::{GlobalAlloc, Layout};
use core::ffi::c_void;
use core::fmt::Write;

use crate::ffi;
use crate::pure::Fixed;

/// The most `malloc` and `realloc` align to.
const MALLOC_ALIGN: usize = 16;

struct LibraryHeap;

// SAFETY: the library's allocator, which hands a block to one owner until it is freed, aligned as asked.
unsafe impl GlobalAlloc for LibraryHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: a size and a power of two.
        unsafe {
            if layout.align() <= MALLOC_ALIGN {
                ffi::malloc(layout.size()).cast()
            } else {
                ffi::aligned_alloc(layout.align(), layout.size()).cast()
            }
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        // SAFETY: `ptr` is a block of this allocator (the contract).
        unsafe { ffi::free(ptr.cast::<c_void>()) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: as the contract of `GlobalAlloc::realloc`; a block aligned above `malloc`'s is moved by hand, which keeps its alignment.
        unsafe {
            if layout.align() <= MALLOC_ALIGN {
                return ffi::realloc(ptr.cast(), new_size).cast();
            }
            let new = ffi::aligned_alloc(layout.align(), new_size).cast::<u8>();
            if !new.is_null() {
                core::ptr::copy_nonoverlapping(ptr, new, layout.size().min(new_size));
                ffi::free(ptr.cast());
            }
            new
        }
    }
}

#[global_allocator]
static HEAP: LibraryHeap = LibraryHeap;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let mut text = Fixed::<512>::new();
    let _ = write!(text, "{info}");
    let text = text.as_bytes();
    // SAFETY: `text` is readable for its length.
    unsafe { ffi::os_panic(text.as_ptr(), text.len()) }
}
