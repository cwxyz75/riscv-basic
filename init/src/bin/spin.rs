//! A program that never ends on its own: it prints `spinning` to STDOUT (when it has one) and
//! then sleeps in a loop. It is the job Ctrl-C must kill (S4d), and later the shell's `spin`. `spin tick` says `tick` every 50 ms instead, and ends when its
//! output is closed (a refusal of the write for room is not the end: NR15's test spends the quota its pipe is charged to).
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
