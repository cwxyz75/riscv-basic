//! A program that never ends on its own: it prints `spinning` to STDOUT (when it has one) and
//! then sleeps in a loop. It is the job Ctrl-C must kill (S4d), and later the shell's `spin`. `spin tick` says `tick` every 50 ms instead, and ends when its
//! output is closed (a refusal of the write for room is not the end: NR15's test spends the quota its pipe is charged to).
//!
//! `spin children <mode> <code>` is what `libc/tests/c/children.c`'s `child_main` does, for the suite, which starts this program (the smallest
//! there is) for the 200 children: two hundred copies of `ctest`, or of `hello`, do not fit the test machine.
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../prog.rs"]
mod prog;

use oslibc::native;

prog::entry!(run);

fn run() -> i32 {
    let p = match prog::start() {
        Ok(p) => p,
        Err(c) => return c,
    };
    let _ = p.out(b"spinning\n");
    if p.args().first().map(|a| a.as_slice()) == Some(b"tick") {
        loop {
            // (a reader that is gone is `SIGPIPE`, which ends the program here; any other refusal is not the end)
            if native::write_all(prog::STDOUT, b"tick\n") == Err(32) {
                return 0; // (EPIPE, with the signal ignored)
            }
            rt::io::nap(50);
        }
    }
    loop {
        rt::io::nap(100);
    }
}
