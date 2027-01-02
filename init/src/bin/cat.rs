//! `cat [file...]`: the files, or STDIN, copied to STDOUT. A file that cannot be read is reported
//! (`cat: <file>: not found`) and the exit code is 1, but the other files are still copied.
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../prog.rs"]
mod prog;

use oslibc::native::{self, File};

fn copy_stdin(p: &prog::Prog) -> Result<(), i32> {
    let mut buf = [0u8; 8192];
    loop {
        match native::read(prog::STDIN, &mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => p.out(&buf[..n])?,
            Err(_) => return Err(1),
        }
    }
}

/// Copy one file; `Ok(false)` means it could not be read (already reported).
fn copy_file(p: &prog::Prog, path: &[u8]) -> Result<bool, i32> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) => {
            p.complain(path, prog::why(e))?;
            return Ok(false);
        }
    };
    let mut buf = [0u8; 8192];
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(true),
            Ok(n) => p.out(&buf[..n])?,
            Err(e) => {
                p.complain(path, prog::why(e))?;
                return Ok(false);
            }
        }
    }
}

prog::entry!(run);

fn run() -> i32 {
    let p = match prog::start() {
        Ok(p) => p,
        Err(c) => return c,
    };
    if p.args().is_empty() {
        return match copy_stdin(&p) {
            Ok(()) => 0,
            Err(c) => c,
        };
    }
    let mut code = 0;
    for path in p.args() {
        match copy_file(&p, path) {
            Ok(true) => {}
            Ok(false) => code = 1,
            Err(c) => return c,
        }
    }
    code
}
