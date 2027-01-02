//! `cat [file...]`: the files, or STDIN, copied to STDOUT. A file that cannot be read is reported
//! (`cat: <file>: not found`) and the exit code is 1, but the other files are still copied.
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../common.rs"]
mod common;
os::entry!(run);

fn copy_stdin() -> Result<(), i32> {
    let mut buf = [0u8; 8192];
    loop {
        match os::stdin().read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => common::out(&buf[..n])?,
            Err(_) => return Err(1),
        }
    }
}

/// Copy one file; `Ok(false)` means it could not be read (already reported).
fn copy_file(args: os::Args, path: &[u8]) -> Result<bool, i32> {
    let file = match os::File::open(path) {
        Ok(f) => f,
        Err(e) => {
            common::complain(args, path, common::why(e))?;
            return Ok(false);
        }
    };
    let mut buf = [0u8; 8192];
    loop {
        match file.stream().read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => common::out(&buf[..n])?,
            Err(e) => {
                common::complain(args, path, common::why(e))?;
                return Ok(false);
            }
        }
    }
}

fn run(args: os::Args) -> i32 {
    let files = common::operands(args);
    if files.is_empty() {
        return match copy_stdin() {
            Ok(()) => 0,
            Err(c) => c,
        };
    }
    let mut code = 0;
    for path in files {
        match copy_file(args, path) {
            Ok(true) => {}
            Ok(false) => code = 1,
            Err(c) => return c,
        }
    }
    code
}
