//! Shared start-up and output helpers of the small user programs (`echo`, `cat`, `ls`, `probe`, `spin`, ...): included with `#[path]`, because each program is
//! its own binary. They start as C programs do (`oslibc::run_main`, through [`entry!`]), so their standard streams are descriptors 0, 1 and 2 of the one table
//! and their paths resolve against the library's namespace and working directory, whoever started them (S4-SPEC, the amendments of 2026-12-30; OT2).
#![allow(dead_code)]

use alloc::vec::Vec;
use oslibc::native::{self, DirEntryInfo, File};
use rt::startup::{Env, EXIT_BAD_STARTUP};

/// The program's entry: the library's start, which calls `main`, which is `$run` (`fn() -> i32`, the exit status).
macro_rules! entry {
    ($run:path) => {
        #[no_mangle]
        pub fn app_main() -> i32 {
            oslibc::run_main()
        }

        #[no_mangle]
        pub extern "C" fn main(
            _argc: core::ffi::c_int,
            _argv: *mut *mut core::ffi::c_char,
        ) -> core::ffi::c_int {
            $run()
        }
    };
}
pub(crate) use entry;

pub const STDIN: i32 = 0;
pub const STDOUT: i32 = 1;

pub struct Prog {
    /// The startup message, for arguments, the environment and services (never the standard streams or the working directory).
    pub env: &'static Env,
}

/// The startup message the library read; `Err` is the exit code to return.
pub fn start() -> Result<Prog, i32> {
    match native::env() {
        Some(env) => Ok(Prog { env }),
        None => Err(EXIT_BAD_STARTUP),
    }
}

impl Prog {
    /// The arguments after the program name.
    pub fn args(&self) -> &'static [falloc::FVec<u8>] {
        self.env.startup.args.get(1..).unwrap_or(&[])
    }

    pub fn name(&self) -> &'static [u8] {
        self.env.startup.args.first().map_or(&b"?"[..], |a| &a[..])
    }

    /// Write to standard output. `Err` is the exit code to return. A reader that has gone is `SIGPIPE`, which ends the program unless it is ignored.
    pub fn out(&self, bytes: &[u8]) -> Result<(), i32> {
        native::write_all(STDOUT, bytes).map_err(|_| 1)
    }

    /// `name: message` on standard output (errors go to the same stream as output, S4-SPEC section 8).
    pub fn complain(&self, what: &[u8], why: &str) -> Result<(), i32> {
        let mut line: Vec<u8> = Vec::new();
        line.extend_from_slice(self.name());
        line.extend_from_slice(b": ");
        if !what.is_empty() {
            line.extend_from_slice(what);
            line.extend_from_slice(b": ");
        }
        line.extend_from_slice(why.as_bytes());
        line.push(b'\n');
        self.out(&line)
    }

    /// The whole contents of a file (`Err` is an `errno`).
    pub fn read_file(&self, path: &[u8]) -> Result<Vec<u8>, i32> {
        let f = File::open(path)?;
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match f.read(&mut buf)? {
                0 => return Ok(data),
                n => data.extend_from_slice(&buf[..n]),
            }
        }
    }

    /// The entries of a directory.
    pub fn read_dir(&self, path: &[u8]) -> Result<Vec<DirEntryInfo>, i32> {
        native::read_dir(path)
    }
}

/// The word for an `errno` in the programs' messages.
pub fn why(errno: i32) -> &'static str {
    match errno {
        2 => "not found",           // ENOENT
        21 => "not a file",         // EISDIR
        20 => "not a directory",    // ENOTDIR
        22 | 36 | 84 => "bad path", // EINVAL, ENAMETOOLONG, EILSEQ
        13 => "access denied",      // EACCES
        28 => "no space left",      // ENOSPC
        122 => "over quota",        // EDQUOT
        _ => "error",
    }
}
