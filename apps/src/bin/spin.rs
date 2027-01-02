//! A program that never ends on its own: it prints `spinning` to STDOUT (when it has one) and
//! then sleeps in a loop. It is the job Ctrl-C must kill (S4d), and later the shell's `spin`. `spin tick` says `tick` every 50 ms instead, and ends when its
//! output is closed (a refusal of the write for room is not the end: NR15's test spends the quota its pipe is charged to).
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../common.rs"]
mod common;

os::entry!(run);

fn run(args: os::Args) -> i32 {
    let _ = common::out(b"spinning\n");
    if args.get(1) == Some(b"tick") {
        loop {
            // (a reader that is gone is `SIGPIPE`, which ends the program here; any other refusal is not the end)
            if os::stdout().write_all(b"tick\n") == Err(os::Error(32)) {
                return 0; // (EPIPE, with the signal ignored)
            }
            os::sleep_ms(50);
        }
    }
    loop {
        os::sleep_ms(100);
    }
}
