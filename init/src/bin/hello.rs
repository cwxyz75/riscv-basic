//! A small program that uses the S4a runtime: it reads its startup message, grows the heap,
//! prints its arguments to STDOUT and copies STDIN to STDOUT until end of stream. The exit
//! code is the number of arguments (or a negative code for a bad or missing startup message).
#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use proto::startup::Role;
use rt::io;
use rt::startup::{self, EnvError, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};

/// `echo` sends back what it reads until the end; `exit` ends with `code` once it has read a byte; `stay` ends with `code` at the end of
/// its input.
fn child(args: &[Vec<u8>], stdin: u64, stdout: u64) -> i32 {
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

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let (Some(stdin), Some(stdout)) = (env.handle(Role::Stdin), env.handle(Role::Stdout)) else {
        return 3;
    };
    // (LLIM3) `hello args child <case> ...`: what `libc/tests/c/args.c`'s `child_main` does, for the suite, which starts this program for the C test's
    // children: it says what it was given (the count, the bytes and an FNV-1a of every string) in the same line
    if env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"args")
        && env.startup.args.get(2).map(|a| a.as_slice()) == Some(b"child")
    {
        // (the strings' VMO was read and its handle closed by `rt::startup::read`: a VMO among the handles is one left open)
        if env.handles.iter().any(|&h| {
            h != 0 && rt::sys::handle_basic(h).is_ok_and(|b| b.kind == rt::abi::info::kind::VMO)
        }) {
            return 90;
        }
        let ours = |e: &[u8]| {
            [
                &b"STDIN="[..],
                b"STDOUT=",
                b"STDERR=",
                b"__OS_RLIMIT_NOFILE=",
            ]
            .iter()
            .any(|p| e.starts_with(p))
        };
        let (mut h, mut bytes, mut envc) = (2_166_136_261u32, 0usize, 0usize);
        let mut feed = |s: &[u8]| {
            for &b in s {
                h = (h ^ u32::from(b)).wrapping_mul(16_777_619);
            }
            bytes += s.len();
            h = h.wrapping_mul(16_777_619);
        };
        for a in env.startup.args.iter().skip(1) {
            feed(a);
        }
        for e in env.startup.env.iter().filter(|e| !ours(e)) {
            envc += 1;
            feed(e);
        }
        let case = env.startup.args.get(3).map_or(&b"?"[..], |a| a.as_slice());
        let line = alloc::format!(
            "{}: argc {}, envc {envc}, bytes {bytes}, fnv {h:08x}\n",
            String::from_utf8_lossy(case),
            env.startup.args.len()
        );
        return if io::write_all(stdout, line.as_bytes()).is_ok() {
            0
        } else {
            91
        };
    }
    // (LSC5) `hello children <mode> <code>`: what `libc/tests/c/children.c`'s `child_main` does, for the suite, which starts this program
    // (a seventh of `ctest`'s size) for the 200 children: two hundred copies of `ctest` do not fit the test machine
    if env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"children") {
        return child(&env.startup.args, stdin, stdout);
    }
    // Force the heap to grow well past its first chunk, and check what we stored.
    let big: Vec<u8> = (0..524_288u32).map(|i| i as u8).collect();
    let sum: u64 = big.iter().map(|&b| u64::from(b)).sum();
    if sum != 2048 * (255 * 256 / 2) {
        return 90;
    }
    drop(big);
    let arg1 = env.startup.args.get(1).map(|a| a.as_slice());
    if arg1 == Some(b"commit") {
        // (T322) `hello commit <pages>`: commit that many pages of its job's memory (the VMOs are charged whole and take no frame until touched), say how
        // many it got on STDOUT, and hold them until it is ended: the hog `memd`'s test marks, or does not.
        let want: u64 = env
            .startup
            .args
            .get(2)
            .and_then(|a| core::str::from_utf8(a).ok())
            .and_then(|a| a.parse().ok())
            .unwrap_or(0);
        let (mut got, mut chunk) = (0u64, want.min(1 << 16));
        while got < want && chunk > 0 {
            let n = chunk.min(want - got);
            if rt::sys::vmo_create(n).status == 0 {
                got += n;
            } else {
                chunk /= 2;
            }
        }
        let line = alloc::format!("committed {got}\n");
        let _ = io::write_all(stdout, line.as_bytes());
        loop {
            io::nap(50);
        }
    }
    if arg1 == Some(b"hog") || arg1 == Some(b"trim") {
        if arg1 == Some(b"trim") {
            // (T207 PR 5) the heap gives memory back: three rounds of 32 MiB made and freed, and then the cap is still a clean failure
            for _ in 0..3 {
                let mut blocks: Vec<Vec<u8>> = Vec::new();
                for _ in 0..32 {
                    let mut b: Vec<u8> = Vec::new();
                    if b.try_reserve_exact(1 << 20).is_err() {
                        return 94;
                    }
                    b.resize(1 << 20, 7);
                    blocks.push(b);
                }
            }
        }
        // allocate 1 MiB blocks until the heap says no: it must fail gracefully at its job's limit (the heap has no ceiling of its own, LLIM1)
        let touch = env.startup.args.get(2).map(|a| a.as_slice()) == Some(b"touch");
        let mut blocks: Vec<Vec<u8>> = Vec::new();
        loop {
            let mut b: Vec<u8> = Vec::new();
            if b.try_reserve_exact(1 << 20).is_err() {
                break;
            }
            // (the memory is reserved from the heap, not touched: the test is about the cap; with `touch`, every page of every block is written,
            // T307: what the allocator handed out is there to be used, it never faults)
            if touch {
                b.resize(1 << 20, 7);
            }
            blocks.push(b);
        }
        return blocks.len() as i32;
    }
    let mut line = String::from("args=");
    for (i, a) in env.startup.args.iter().enumerate() {
        if i > 0 {
            line.push(' ');
        }
        line.push_str(&String::from_utf8_lossy(a));
    }
    line.push('\n');
    if io::write_all(stdout, line.as_bytes()).is_err() {
        return 91;
    }
    let mut buf = [0u8; 256];
    loop {
        match io::read(stdin, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if io::write_all(stdout, &buf[..n]).is_err() {
                    return 92;
                }
            }
            Err(_) => return 93,
        }
    }
    env.startup.args.len() as i32
}
