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

/// How many connections `probe accounts once` asks of each entry: more than the 16 an account once held, fewer than the handles a program's
/// job allows (a program has no connection limit of its own now, QDEF2, so the count is what it asked for).
const ASKED: usize = 50;

/// Clone a namespace entry's connection until the server refuses or `ASKED` are made; how many were made (held in `held`); `usize::MAX` if the
/// program has no such entry.
fn clone_until_refused(entry: &[u8], p: &prog::Prog, held: &mut alloc::vec::Vec<Fs>) -> usize {
    let Some(h) = p.env.namespace(entry) else {
        return usize::MAX; // (an entry that is not there is not an entry that was refused)
    };
    let mut dir = Fs::new(h);
    let mut n = 0;
    while n < ASKED {
        match dir.clone_conn(rights::READ | rights::ENUMERATE) {
            Ok(c) => held.push(c),
            Err(_) => break,
        }
        n += 1;
    }
    n
}

/// `probe accounts once`: fifty connections of the working directory and of `/tmp`, one after the other. A program has no limit on its
/// connections to a server of its own (QDEF2, OD409): all are made.
/// `probe accounts child`: three clones of the working directory, then one child (`probe accounts once`, asked of the shell through
/// the spawn grant) that runs to its end: what the child can take is what is left of this program's account.
fn accounts_once(p: &prog::Prog, with_child: bool) -> i32 {
    let mut held = alloc::vec::Vec::new();
    let mut spawn_status = None;
    if with_child {
        let _ = clone_until_refused_n(b".", p, &mut held, 3);
        spawn_status = Some(spawn_child(p));
    }
    let n1 = clone_until_refused(b".", p, &mut held);
    let n2 = clone_until_refused(b"/tmp", p, &mut held);
    let line = match spawn_status {
        Some(st) => format!("parent clones {n1} tmp {n2} child status {st}\n"),
        None => format!("clones {n1} tmp {n2}\n"),
    };
    for c in held {
        c.close();
    }
    match p.out(line.as_bytes()) {
        Ok(()) => 0,
        Err(c) => c,
    }
}

fn clone_until_refused_n(
    entry: &[u8],
    p: &prog::Prog,
    held: &mut alloc::vec::Vec<Fs>,
    n: usize,
) -> usize {
    let Some(h) = p.env.namespace(entry) else {
        return 0;
    };
    let mut dir = Fs::new(h);
    let mut made = 0;
    while made < n {
        match dir.clone_conn(rights::READ | rights::ENUMERATE) {
            Ok(c) => held.push(c),
            Err(_) => break,
        }
        made += 1;
    }
    made
}

/// Ask the shell to start `probe accounts once` with this program's output, and wait for it to end: the shell's status.
fn spawn_child(p: &prog::Prog) -> i32 {
    use rt::abi::rights::Rights;
    let Some(ch) = p.env.handle(proto::startup::Role::ServiceSpawn) else {
        return -1;
    };
    let Some(out) = p.stdout else {
        return -2;
    };
    let msg = match proto::spawn::encode_inline(1, b"probe", &[b"probe", b"accounts", b"once"], &[])
    {
        Ok(m) => m,
        Err(_) => return -3,
    };
    let mut hs = [0u64; 3];
    for h in hs.iter_mut() {
        let d = sys::handle_duplicate(out, Rights::SAME.0);
        if d.status != 0 {
            return d.status;
        }
        *h = d.a1 as u64;
    }
    let w = sys::channel_write(ch, msg.as_ptr(), msg.len(), hs.as_ptr(), hs.len());
    if w.status != 0 {
        return w.status;
    }
    let deadline = sys::clock_get() + 30_000;
    let wait = sys::object_wait(
        ch,
        rt::abi::signals::READABLE | rt::abi::signals::PEER_CLOSED,
        deadline,
    );
    if wait.status != 0 {
        return wait.status;
    }
    let mut buf = [0u8; 16];
    let mut ph = [0u64; 1];
    let r = sys::channel_read(ch, buf.as_mut_ptr(), buf.len(), ph.as_mut_ptr(), 1);
    if r.status != 0 {
        return r.status;
    }
    let Some((_, status, _)) = proto::spawn::decode_reply(&buf[..r.a1]) else {
        return -4;
    };
    if status == 0 && r.a2 == 1 {
        sys::object_wait(ph[0], rt::abi::signals::TERMINATED, deadline);
        sys::handle_close(ph[0]);
    }
    status
}

fn accounts(p: &prog::Prog) -> i32 {
    match p.args().get(1).map(|a| &a[..]) {
        Some(b"once") => return accounts_once(p, false),
        Some(b"child") => return accounts_once(p, true),
        _ => {}
    }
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

/// `probe retry` (T296, OD189): ask the shell to start `probe accounts once` with this program's output, drop the reply, ask again
/// with the same id and the retry mark (no handles), and say what came back. The shell answers a request it already did with the
/// first outcome and starts nothing: one "clones" line from the child, then this program's line, and no reply to wait for.
fn retry_spawn(p: &prog::Prog) -> i32 {
    use rt::abi::rights::Rights;
    use rt::abi::signals;
    let (Some(ch), Some(out)) = (p.env.handle(proto::startup::Role::ServiceSpawn), p.stdout) else {
        return 1;
    };
    let Ok(msg) = proto::spawn::encode_inline(9, b"probe", &[b"probe", b"accounts", b"once"], &[])
    else {
        return 2;
    };
    let mut hs = [0u64; 3];
    for h in hs.iter_mut() {
        let d = sys::handle_duplicate(out, Rights::SAME.0);
        if d.status != 0 {
            return 3;
        }
        *h = d.a1 as u64;
    }
    if sys::channel_write(ch, msg.as_ptr(), msg.len(), hs.as_ptr(), hs.len()).status != 0 {
        return 4;
    }
    let deadline = sys::clock_get() + 30_000;
    let ready = signals::READABLE | signals::PEER_CLOSED;
    if sys::object_wait(ch, ready, deadline).status != 0 {
        return 5;
    }
    let mut first = [0u8; 16];
    let mut ph = [0u64; 1];
    let r = sys::channel_read(ch, first.as_mut_ptr(), first.len(), ph.as_mut_ptr(), 1);
    if r.status != 0 || r.a2 != 1 {
        return 6;
    }
    let first = &first[..r.a1];
    // the reply is "lost": send the request again, marked, with no handles
    let again = proto::retry::marked(&msg);
    if sys::channel_write(ch, again.as_ptr(), again.len(), core::ptr::null(), 0).status != 0 {
        return 7;
    }
    if sys::object_wait(ch, ready, deadline).status != 0 {
        return 8;
    }
    let mut second = [0u8; 16];
    let r2 = sys::channel_read(
        ch,
        second.as_mut_ptr(),
        second.len(),
        core::ptr::null_mut(),
        0,
    );
    if r2.status != 0 {
        return 9;
    }
    let same = &second[..r2.a1] == first;
    // the child ends; nothing more arrives for the retry
    sys::object_wait(ph[0], signals::TERMINATED, deadline);
    sys::handle_close(ph[0]);
    let extra = sys::object_wait(ch, signals::READABLE, sys::clock_get() + 300).status == 0;
    let status = proto::spawn::decode_reply(first).map_or(-1, |r| r.1);
    let line = format!(
        "retry: status {status} same reply {} extra reply {}\n",
        if same { "yes" } else { "no" },
        if extra { "yes" } else { "no" }
    );
    if let Err(c) = p.out(line.as_bytes()) {
        return c;
    }
    // a signal to ourselves: delivered once, however many times the request is sent
    let pid = p
        .env
        .var(b"PID")
        .and_then(|v| core::str::from_utf8(v).ok()?.parse::<u32>().ok());
    let (Some(pid), Some(sigch)) = (pid, p.env.handle(proto::startup::Role::SignalChannel)) else {
        return 10;
    };
    let sig = proto::spawn::encode_signal(10, pid, 10);
    if sys::channel_write(ch, sig.as_ptr(), sig.len(), core::ptr::null(), 0).status != 0 {
        return 11;
    }
    if sys::object_wait(ch, ready, deadline).status != 0 {
        return 12;
    }
    let mut a = [0u8; 16];
    let ra = sys::channel_read(ch, a.as_mut_ptr(), a.len(), core::ptr::null_mut(), 0);
    let again = proto::retry::marked(&sig);
    if ra.status != 0
        || sys::channel_write(ch, again.as_ptr(), again.len(), core::ptr::null(), 0).status != 0
        || sys::object_wait(ch, ready, deadline).status != 0
    {
        return 13;
    }
    let mut b = [0u8; 16];
    let rb = sys::channel_read(ch, b.as_mut_ptr(), b.len(), core::ptr::null_mut(), 0);
    if rb.status != 0 {
        return 14;
    }
    let mut delivered = 0;
    while sys::object_wait(sigch, signals::READABLE, sys::clock_get() + 300).status == 0 {
        let mut one = [0u8; 4];
        if sys::channel_read(sigch, one.as_mut_ptr(), one.len(), core::ptr::null_mut(), 0).status
            != 0
        {
            break;
        }
        delivered += 1;
    }
    let line = format!(
        "signal: status {} same reply {} delivered {delivered}\n",
        proto::spawn::decode_reply(&a[..ra.a1]).map_or(-1, |r| r.1),
        if a[..ra.a1] == b[..rb.a1] {
            "yes"
        } else {
            "no"
        }
    );
    match p.out(line.as_bytes()) {
        Ok(()) => 0,
        Err(c) => c,
    }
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
    if p.args().first().map(|a| &a[..]) == Some(&b"retry"[..]) {
        return retry_spawn(&p);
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
