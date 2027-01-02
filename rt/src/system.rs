//! The static half of a dynamic program of the system set (DL8 8C; `docs/reference/LIBOS-ABI.md`, "The system set"). `rt` is linked into the program,
//! which also runs under `libos.so`, the program's loader, with an `rt` of its own. What a process has one of is the library's: this declares the system
//! surface (`system_surface!`, the names at `LIBOS_SYSTEM`) and makes the program's allocator and entry from it. The program enters no C call of the
//! library's, so nothing of the C layer is set up for it.

use crate::startup::{Env, EnvError};
use core::alloc::{GlobalAlloc, Layout};
use core::arch::global_asm;
use core::mem::MaybeUninit;

macro_rules! declare {
    ($($(#[$doc:meta])* fn $name:ident($($arg:ident: $ty:ty),*) $(-> $ret:ty)?;)*) => {
        extern "C" {
            $($(#[$doc])* fn $name($($arg: $ty),*) $(-> $ret)?;)*
        }
    };
}
crate::system_surface!(declare);

struct LibraryHeap;

// SAFETY: the library's allocator (`rt::heap`, as `rtcore` exports it), which hands a block to one owner until it is freed, aligned as asked.
unsafe impl GlobalAlloc for LibraryHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if refusing() {
            return core::ptr::null_mut();
        }
        // SAFETY: a layout's size and alignment.
        unsafe { __libos_sys_alloc(layout.size(), layout.align()) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` is a block of this allocator with this layout (the contract).
        unsafe { __libos_sys_free(ptr, layout.size(), layout.align()) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if refusing() {
            return core::ptr::null_mut();
        }
        // SAFETY: as the contract of `GlobalAlloc::realloc`.
        unsafe { __libos_sys_realloc(ptr, layout.size(), layout.align(), new_size) }
    }
}

#[global_allocator]
static HEAP: LibraryHeap = LibraryHeap;

/// FA13's negative control (`netd`, never in a shipped image): while set, this program's allocator refuses every allocation, as the static
/// heap does.
#[cfg(feature = "fault-alloc-refuse-every")]
pub(crate) static FAULT_REFUSE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

fn refusing() -> bool {
    #[cfg(feature = "fault-alloc-refuse-every")]
    return FAULT_REFUSE.load(core::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "fault-alloc-refuse-every"))]
    false
}

/// [`crate::startup::namespace`].
pub(crate) fn namespace(prefix: &[u8]) -> Option<u64> {
    // SAFETY: `prefix` is readable for its length.
    let h = unsafe { __libos_sys_namespace(prefix.as_ptr(), prefix.len()) };
    (h != 0).then_some(h)
}

/// The startup message, moved out of the library, whose heap it is on and this program's too.
pub(crate) fn startup() -> Result<Env, EnvError> {
    let mut env = MaybeUninit::<Env>::uninit();
    // SAFETY: room for an `Env`, whose size is said.
    let r = unsafe { __libos_sys_startup(env.as_mut_ptr().cast(), size_of::<Env>()) };
    match r {
        // SAFETY: 0 says the library wrote the whole value, of the same build's type.
        0 => Ok(unsafe { env.assume_init() }),
        1 => Err(EnvError::NoMessage),
        _ => Err(EnvError::Read(abi::status::Status::InvalidArgs.code())),
    }
}

pub(crate) fn panic(text: &str) -> ! {
    // SAFETY: `text` is readable for its length.
    unsafe { __libos_sys_panic(text.as_ptr(), text.len()) }
}

// (the loader jumps here, with the thread's block made and the program's static TLS in it)
global_asm!(
    r#"
    .section .text._start,"ax",@progbits
    .globl _start
    .type _start, @function
_start:
    li s0, 0            # (the end of every walk of frame records, `trace.rs`)
    li ra, 0
    tail {start}
    .size _start, . - _start
"#,
    start = sym system_start
);

extern "C" fn system_start() -> ! {
    extern "Rust" {
        fn app_main() -> i32;
    }
    // SAFETY: a call of the library's with no argument.
    crate::library::init(unsafe { __libos_sys_libsys_base() });
    // SAFETY: `app_main` is defined by the program being linked, with this signature.
    let code = unsafe { app_main() };
    crate::sys::exit(code)
}
