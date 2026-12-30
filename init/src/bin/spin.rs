//! A program that never ends on its own: it prints `spinning` to STDOUT (when it has one) and
//! then sleeps in a loop. It is the job Ctrl-C must kill (S4d), and later the shell's `spin`. `spin tick` says `tick` every 50 ms instead, and ends when its
//! output is closed (a refusal of the write for room is not the end: NR15's test spends the quota its pipe is charged to).
//!
//! `spin children <mode> <code>` is what `libc/tests/c/children.c`'s `child_main` does, for the suite, which starts this program (the smallest
//! there is) for the 200 children: two hundred copies of `ctest`, or of `hello`, do not fit the test machine.
#![no_std]
#![no_main]

extern crate alloc;

use proto::startup::Role;
use rt::io;
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    if env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"children") {
        let (Some(stdin), Some(stdout)) = (env.handle(Role::Stdin), env.handle(Role::Stdout))
        else {
            return EXIT_BAD_STARTUP;
        };
        return child(&env.startup.args, stdin, stdout);
    }
    if let Some(out) = env.handle(Role::Stdout) {
        let _ = io::write_all(out, b"spinning\n");
    }
    if env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"tick") {
        let Some(out) = env.handle(Role::Stdout) else {
            return 1;
        };
        loop {
            if let Err(io::IoError::PeerClosed) = io::write_all(out, b"tick\n") {
                return 0;
            }
            io::nap(50);
        }
    }
    loop {
        io::nap(100);
    }
}

/// `echo` sends back what it reads until the end; `exit` ends with `code` once it has read a byte; `stay` ends with `code` at the end of
/// its input.
fn child(args: &[falloc::FVec<u8>], stdin: u64, stdout: u64) -> i32 {
    let mode = args.get(2).map_or(&b""[..], |a| a.as_slice());
    let code: i32 = args
        .get(3)
        .and_then(|a| core::str::from_utf8(a).ok())
        .and_then(|a| a.parse().ok())
        .unwrap_or(0);
    let mut c = [0u8; 1];
    if mode == b"echo" {
        while let Ok(1) = io::read(stdin, &mut c) {
            if io::write_all(stdout, &c).is_err() {
                return 125;
            }
        }
        return 0;
    }
    let want = usize::from(mode.starts_with(b"exit"));
    match io::read(stdin, &mut c) {
        Ok(n) if n == want => code,
        _ => 124,
    }
}
