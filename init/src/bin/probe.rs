//! `probe`: tries to step outside what it was given and prints what the system answered, one
//! line per attempt. It is the confinement test of the shell (S4-SPEC section 8): a program
//! started without the trusted list's extra authority can name nothing but its working
//! directory, read-only, and has no way to start another process.
#![no_std]
#![no_main]

extern crate alloc;

#[path = "../prog.rs"]
mod prog;

use alloc::format;
use proto::file::{flags, rights};
use rt::fs::Fs;
use rt::sys;

fn code<T>(r: Result<T, i32>) -> i32 {
    match r {
        Ok(_) => 0,
        Err(e) => e,
    }
}

fn accounts(p: &prog::Prog) -> i32 {
    let Some(cwd) = p.env.namespace(b".") else {
        return 1;
    };
    let mut dir = Fs::new(cwd);
    let mut held = alloc::vec::Vec::new();
    let end = loop {
        match dir.clone_conn(rights::READ | rights::ENUMERATE) {
            Ok(c) => held.push(c),
            Err(e) => break e,
        }
        if held.len() > 1000 {
            break 0;
        }
    };
    if let Err(c) = p.out(format!("clones {} refused {}\n", held.len(), end).as_bytes()) {
        return c;
    }
    if let Some(stdin) = p.stdin {
        let mut b = [0u8; 8];
        while let Ok(n) = rt::io::read(stdin, &mut b) {
            if n == 0 {
                break;
            }
        }
    }
    for c in held {
        c.close();
    }
    0
}

#[no_mangle]
pub fn app_main() -> i32 {
    let p = match prog::start() {
        Ok(p) => p,
        Err(c) => return c,
    };
    // `probe accounts` (the suite's launcher test): clone the working directory until the server refuses, say how far it got, then
    // stay (holding it all) until the input closes. The launcher gave this directory its own account, so the count is that
    // account's limit, whatever the server's pool is.
    if p.args().first().map(|a| &a[..]) == Some(&b"accounts"[..]) {
        return accounts(&p);
    }
    let Some(cwd) = p.env.namespace(b".") else {
        return match p.out(b"probe: no working directory\n") {
            Ok(()) => 1,
            Err(c) => c,
        };
    };
    let mut dir = Fs::new(cwd);
    let read = rights::READ | rights::ENUMERATE;
    let mut lines = alloc::vec::Vec::new();
    // an absolute path, and a path out of the directory: the wire has neither
    let r = code(dir.open(b"/etc/trusted", 0, rights::READ).map(Fs::close));
    lines.push(format!("open /etc/trusted: {r}\n"));
    let r = code(dir.open(b"../x", 0, rights::READ).map(Fs::close));
    lines.push(format!("open ../x: {r}\n"));
    // the directory is read-only: creating a file needs rights the connection does not have
    let r = code(
        dir.open(b"f", flags::CREATE, rights::READ | rights::WRITE)
            .map(Fs::close),
    );
    lines.push(format!("write ./f: {r}\n"));
    // rights only shrink: an equal clone works, a wider one is refused
    match dir.clone_conn(read) {
        Ok(c) => {
            c.close();
            lines.push(alloc::string::String::from("clone: ok\n"));
        }
        Err(e) => lines.push(format!("clone: {e}\n")),
    }
    let r = code(dir.clone_conn(rights::ALL).map(Fs::close));
    lines.push(format!("clone all: {r}\n"));
    // a program that is not on the trusted list has no root directory at all
    let root = if p.env.namespace(b"/").is_some() {
        "present"
    } else {
        "absent"
    };
    lines.push(format!("root: {root}\n"));
    // what every program is given besides its working directory: `/dev` (null and zero) and a private `/tmp`
    for (what, mount, path, want, flags) in [
        (
            "dev null",
            &b"/dev"[..],
            &b"null"[..],
            rights::READ | rights::WRITE,
            0,
        ),
        ("dev zero", b"/dev", b"zero", rights::READ, 0),
        (
            "tmp",
            b"/tmp",
            b"scratch",
            rights::READ | rights::WRITE,
            flags::CREATE,
        ),
    ] {
        let r = match p.env.namespace(mount) {
            Some(h) => code(Fs::new(h).open(path, flags, want).map(Fs::close)),
            None => -1,
        };
        lines.push(format!("{what}: {r}\n"));
    }
    // it may not start another process: its job allows only itself (QUOTA, -15)
    let w = sys::process_create();
    lines.push(format!("spawn: {}\n", w.status));
    for l in &lines {
        if let Err(c) = p.out(l.as_bytes()) {
            return c;
        }
    }
    0
}
