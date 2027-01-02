//! `basic`: the BASIC interpreter of the home computer (the `basic` crate, unchanged) as an ordinary
//! program (S7a, S7-SPEC section 3).
//!
//! `basic` runs an interactive session on stdin/stdout: lines come from the stdin byte stream (the
//! console server delivers whole lines, and `0x04` at the start of a line is end of input), output
//! goes to stdout, the clock is `clock_get`. Ctrl-C ends the foreground job (the console server kills
//! it), so `break_pressed` never fires (work item T47). PEEK and POKE act on a private sparse map;
//! there is no disk.
//!
//! `basic --golden NAME` runs one script of the golden corpus (`/etc/basic/golden/NAME.bas`, `<LOAD>`
//! paths resolved under `/etc/basic`) through the same scripted console as the host golden test
//! (`basic-script`) and prints the transcript; the caller compares it to `NAME.out`. The program never
//! judges itself.
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../common.rs"]
mod common;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use basic::{Interpreter, Io, Line};

/// The console behind the program's stdin and stdout.
struct StdioIo {
    /// Bytes read from stdin and not yet turned into a line.
    pending: Vec<u8>,
    memory: BTreeMap<u64, u8>,
    eof: bool,
}

impl Io for StdioIo {
    fn write_str(&mut self, s: &str) {
        if os::stdout().write_all(s.as_bytes()).is_err() {
            os::exit(1); // (a reader that is gone is `SIGPIPE`: this is every other failure, and the signal ignored)
        }
    }

    fn read_line(&mut self) -> Line {
        loop {
            if let Some(i) = self.pending.iter().position(|&b| b == b'\n') {
                let mut line: Vec<u8> = self.pending.drain(..=i).collect();
                line.pop();
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Line::Text(String::from_utf8_lossy(&line).into_owned());
            }
            if self.eof {
                return Line::Eof;
            }
            // (end of input is a read of nothing: on a terminal the library makes it of a `^D`, on a pipe `0x04` is data)
            let mut buf = [0u8; 256];
            match os::stdin().read(&mut buf) {
                Ok(0) | Err(_) => {
                    self.eof = true;
                    if self.pending.is_empty() {
                        return Line::Eof;
                    }
                    // a last line with no terminator
                    let line = core::mem::take(&mut self.pending);
                    return Line::Text(String::from_utf8_lossy(&line).into_owned());
                }
                Ok(n) => self.pending.extend_from_slice(&buf[..n]),
            }
        }
    }

    fn break_pressed(&mut self) -> bool {
        false
    }

    fn millis(&mut self) -> u64 {
        os::millis()
    }

    fn reboot(&mut self) {
        os::exit(0)
    }

    fn peek(&mut self, addr: u64) -> u8 {
        self.memory.get(&addr).copied().unwrap_or(0)
    }

    fn poke(&mut self, addr: u64, value: u8) {
        self.memory.insert(addr, value);
    }
}

/// Read a file under `/etc/basic`; `None` if it cannot be read.
fn read_under_home(path: &str) -> Option<String> {
    let mut full = String::from("/etc/basic/");
    full.push_str(path);
    String::from_utf8(common::read_file(full.as_bytes()).ok()?).ok()
}

fn golden(args: os::Args, name: &[u8]) -> Result<(), i32> {
    if os::symlink_metadata(b"/").is_err() {
        common::complain(args, b"--golden", "no root namespace")?;
        return Err(1);
    }
    let Ok(name) = core::str::from_utf8(name) else {
        common::complain(args, name, "bad name")?;
        return Err(1);
    };
    let mut script = String::from("golden/");
    script.push_str(name);
    script.push_str(".bas");
    let Some(source) = read_under_home(&script) else {
        common::complain(args, script.as_bytes(), "not found")?;
        return Err(1);
    };
    match basic_script::transcript(&source, &mut read_under_home) {
        Ok(out) => common::out(out.as_bytes()),
        Err(e) => {
            common::complain(args, name.as_bytes(), &e)?;
            Err(1)
        }
    }
}

os::entry!(run);

fn run(argv: os::Args) -> i32 {
    let args = common::operands(argv);
    if args.first() == Some(&&b"--golden"[..]) {
        return match args.get(1) {
            Some(name) if args.len() == 2 => match golden(argv, name) {
                Ok(()) => 0,
                Err(c) => c,
            },
            _ => {
                let _ = common::complain(argv, b"", "usage: basic [--golden NAME]");
                2
            }
        };
    }
    if !args.is_empty() {
        let _ = common::complain(argv, b"", "usage: basic [--golden NAME]");
        return 2;
    }
    let mut io = StdioIo {
        pending: Vec::new(),
        memory: BTreeMap::new(),
        eof: false,
    };
    Interpreter::new().run_session(&mut io);
    0
}
