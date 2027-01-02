//! `ls [-l] [dir]`: the entries of a directory (default `.`), sorted bytewise, one per line, directories suffixed with `/`. With
//! `-l` each line is `<type><permissions> <size> <name>` (the advisory mode of USER-VIEW-SPEC section 6; a link also shows
//! ` -> <target>`).
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../prog.rs"]
mod prog;

use alloc::vec::Vec;
use oslibc::native;

prog::entry!(run);

fn run() -> i32 {
    let p = match prog::start() {
        Ok(p) => p,
        Err(c) => return c,
    };
    let mut args: alloc::vec::Vec<&[u8]> = p.args().iter().map(|a| &a[..]).collect();
    let long = args.first() == Some(&&b"-l"[..]);
    if long {
        args.remove(0);
    }
    let path: &[u8] = args.first().copied().unwrap_or(b".");
    let mut entries = match p.read_dir(path) {
        Ok(e) => e,
        Err(e) => {
            return match p.complain(path, prog::why(e)) {
                Ok(()) => 1,
                Err(c) => c,
            };
        }
    };
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out: Vec<u8> = Vec::new();
    for (name, is_dir, is_link, _, _) in &entries {
        // (the entry's own path, for the calls that describe it)
        let mut full = path.to_vec();
        if full.last() != Some(&b'/') {
            full.push(b'/');
        }
        full.extend_from_slice(name);
        if long {
            // one `lstat` per entry (a link is described itself, with its target)
            let (mode, size) = native::lstat(&full).unwrap_or((0, 0));
            out.push(match mode & 0o170_000 {
                0o040_000 => b'd',
                0o120_000 => b'l',
                0o140_000 => b's',
                _ => b'-',
            });
            for (bit, c) in [
                (0o400, b'r'),
                (0o200, b'w'),
                (0o100, b'x'),
                (0o040, b'r'),
                (0o020, b'w'),
                (0o010, b'x'),
                (0o004, b'r'),
                (0o002, b'w'),
                (0o001, b'x'),
            ] {
                out.push(if mode & bit != 0 { c } else { b'-' });
            }
            out.extend_from_slice(alloc::format!(" {size} ").as_bytes());
        }
        out.extend_from_slice(name);
        if *is_dir {
            out.push(b'/');
        }
        if long && *is_link {
            if let Ok(t) = native::readlink(&full) {
                out.extend_from_slice(b" -> ");
                out.extend_from_slice(&t);
            }
        }
        out.push(b'\n');
    }
    match p.out(&out) {
        Ok(()) => 0,
        Err(c) => c,
    }
}
