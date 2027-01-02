//! The C library (S7c-2, S7-SPEC section 5): C-ABI functions written in Rust over the native runtime.
//! The pure cores live in `cfmt` (and are tested against the host's libc there); this layer is thin
//! glue whose `unsafe` blocks follow the C contract: a pointer argument is valid for what the
//! function's documentation (the C standard) says, and a violation is the caller's undefined
//! behaviour, as in any C library.
//!
//! `no_builtins` is required: otherwise LLVM turns the loops that implement `strlen` or `memchr`
//! back into calls to themselves. `mem*` come from `compiler_builtins`.
#![no_std]
#![no_builtins]
#![allow(
    clippy::missing_safety_doc,
    non_camel_case_types,
    non_upper_case_globals
)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]
// `c_char` is `u8` on RISC-V: the casts document the C semantics (and keep the code portable).
#![allow(clippy::unnecessary_cast)]

extern crate alloc;

mod bundle;
mod cancel;
mod compat;
mod ctype;
mod descflags;
mod dlfcn;
mod errno;
mod fd;
mod fdkinds;
mod file;
mod fork;
mod forkframes;
mod glob;
mod jobctl;
mod layout;
mod lowat;
mod math;
mod misc;
mod msg;
pub mod native;
mod netdb;
mod osabi;
mod peercred;
mod pids;
mod poll;
mod posix2;
mod psync;
mod ptimer;
mod random;
mod reactor;
mod sched;
mod search;
mod setjmp;
mod sig;
mod sigctx;
mod sigsend;
mod sigthread;
mod socket;
mod spawn;
mod start;
pub use dlfcn::{set_loader, Found, Loader, Opened, Unit};
pub use start::set_module_arrays;
// (the loader's locks are the library's: no handler runs on a thread that holds one)
pub use fd::{open_image, Image};
pub use sync::{Mutex as LibraryMutex, MutexGuard as LibraryMutexGuard};

/// An entry into the library (what its locks are taken inside), for the loader, which is not a C call.
pub fn library_entry() -> impl Drop {
    sig::enter()
}
mod stdio;
mod stdlib;
mod string;
mod sync;
mod term;
mod testhooks;
mod thread;
mod time;
mod unix;
mod unixrec;
mod unixrights;
mod wallclock;
mod wchar;
mod words;

pub use start::{__libos_start_main, run_main, Main};
