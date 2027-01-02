//! What the small programs (`echo`, `cat`, `ls`, `ps`, ...) share: included with `#[path]`, because each program is its own binary.
#![allow(dead_code)]

use alloc::vec::Vec;

/// Write to standard output. `Err` is the exit code to return. A reader that has gone is `SIGPIPE`, which ends the program unless it is ignored.
pub fn out(bytes: &[u8]) -> Result<(), i32> {
    os::stdout().write_all(bytes).map_err(|_| 1)
}

/// `name: what: why` on standard output (errors go to the same stream as output, S4-SPEC section 8), `name` the program's.
pub fn complain(args: os::Args, what: &[u8], why: &str) -> Result<(), i32> {
    let mut line: Vec<u8> = Vec::new();
    line.extend_from_slice(args.get(0).unwrap_or(b"?"));
    line.extend_from_slice(b": ");
    if !what.is_empty() {
        line.extend_from_slice(what);
        line.extend_from_slice(b": ");
    }
    line.extend_from_slice(why.as_bytes());
    line.push(b'\n');
    out(&line)
}

/// The arguments after the program's name.
pub fn operands(args: os::Args) -> Vec<&'static [u8]> {
    (1..args.len()).filter_map(|i| args.get(i)).collect()
}

/// The whole contents of a file.
pub fn read_file(path: &[u8]) -> Result<Vec<u8>, os::Error> {
    let f = os::File::open(path)?;
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match f.stream().read(&mut buf)? {
            0 => return Ok(data),
            n => data.extend_from_slice(&buf[..n]),
        }
    }
}

/// The entries of a directory: name, whether it is a directory, whether it is a link.
pub fn read_dir(path: &[u8]) -> Result<Vec<(Vec<u8>, bool, bool)>, os::Error> {
    let mut dir = os::Dir::open(path)?;
    let mut entries = Vec::new();
    while let Some(e) = dir.next_entry() {
        entries.push((e.name.to_vec(), e.is_dir, e.is_link));
    }
    Ok(entries)
}

/// The word for an `errno` in the programs' messages.
pub fn why(e: os::Error) -> &'static str {
    match e.0 {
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
