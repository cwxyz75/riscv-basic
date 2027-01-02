//! The start of `ping` and `netinfo` (DL8 8E): they start as C programs do, so that their standard streams are descriptors 0 to 2 of the library's one
//! table, whoever started them and however (S4-SPEC, the amendments of 2026-12-30), and they speak the network service's protocol with `rt`, linked
//! statically. **Such a tool installs no signal handler and uses no cancellation:** its own `rt` calls are outside the library's signal machinery, so a caught
//! signal would end one as interrupted with the handler not yet run.
//!
//! The service is found in the startup message's `/svc`, which is asked of the library before its start takes the message
//! (`rt::startup::namespace`); the library's namespace holds the same handle, which a program of one thread may call on beside it.

use core::ffi::{c_char, c_int};
use core::sync::atomic::{AtomicU64, Ordering};

static SVC: AtomicU64 = AtomicU64::new(0);

/// The `/svc` directory's handle, if the program has one.
pub fn svc() -> Option<u64> {
    Some(SVC.load(Ordering::Relaxed)).filter(|&h| h != 0)
}

/// [`entry!`]'s: ask for what the start takes, then start.
pub fn start(main: unsafe extern "C" fn(c_int, *mut *mut c_char, *mut *mut c_char) -> c_int) -> ! {
    SVC.store(
        rt::startup::namespace(b"/svc").unwrap_or(0),
        Ordering::Relaxed,
    );
    // SAFETY: the program's one start, with nothing of the library run that needs one.
    unsafe { os::ffi::__libos_start_main(main) }
}

/// The program's entry: `fn run(args: os::Args) -> i32` answers the exit status.
macro_rules! entry {
    ($run:path) => {
        unsafe extern "C" fn c_main(
            argc: core::ffi::c_int,
            argv: *mut *mut core::ffi::c_char,
            _envp: *mut *mut core::ffi::c_char,
        ) -> core::ffi::c_int {
            // SAFETY: the start's own `argc` and `argv`.
            $run(unsafe { os::Args::from_raw(argc, argv) })
        }

        #[no_mangle]
        pub fn app_main() -> i32 {
            tool::start(c_main)
        }
    };
}
pub(crate) use entry;

/// Write to standard output; `Err` is the exit code to return. (A reader that has gone is `SIGPIPE`, which ends the program unless it is ignored.)
pub fn out(bytes: &[u8]) -> Result<(), i32> {
    os::stdout().write_all(bytes).map_err(|_| 1)
}

/// `name: message` on standard output (errors go to the same stream as output, S4-SPEC section 8).
pub fn complain(args: os::Args, why: &str) {
    let mut line = alloc::vec::Vec::new();
    line.extend_from_slice(args.get(0).unwrap_or(b"?"));
    line.extend_from_slice(b": ");
    line.extend_from_slice(why.as_bytes());
    line.push(b'\n');
    let _ = out(&line);
}
