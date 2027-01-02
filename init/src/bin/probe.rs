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
use oslibc::native;
use proto::file::{flags, rights};
use rt::fs::Fs;
use rt::sys;

fn code<T, E: Into<i32>>(r: Result<T, E>) -> i32 {
    match r {
        Ok(_) => 0,
        Err(e) => e.into(),
    }
}

/// How many connections `probe accounts once` asks of each entry: more than the 16 an account once held, fewer than the handles a program's
/// job allows (a program has no connection limit of its own now, QDEF2, so the count is what it asked for).
const ASKED: usize = 50;

/// The connection of a directory the program has: `.` means the library's working directory, any other name is a namespace entry.
fn directory(entry: &[u8], p: &prog::Prog) -> Option<u64> {
    if entry == b"." {
        native::cwd()
    } else {
        p.env.namespace(entry)
    }
}

/// Clone a namespace entry's connection until the server refuses or `ASKED` are made; how many were made (held in `held`); `usize::MAX` if the
/// program has no such entry.
fn clone_until_refused(entry: &[u8], p: &prog::Prog, held: &mut alloc::vec::Vec<Fs>) -> usize {
    let Some(h) = directory(entry, p) else {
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
    let Some(h) = directory(entry, p) else {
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
    let Some(out) = native::socket_handle(prog::STDOUT) else {
        return -2;
    };
    // (SGN6) the child is registered before the shell is asked: the shell starts nothing that has no PID
    let Ok(mut registration) = rt::pid::register(p.env.handle(proto::startup::Role::Process))
    else {
        return -4;
    };
    let msg = match proto::spawn::encode_registered(
        1,
        b"probe",
        &[b"probe", b"accounts", b"once"],
        &[],
        true,
        registration.is_some(),
    ) {
        Ok(proto::spawn::Encoded::Inline(m)) => m,
        _ => return -3,
    };
    // (the child's output and errors are this program's output, one description at 1 and 2; it is given no input)
    let d = sys::handle_duplicate(out, Rights::SAME.0);
    if d.status != 0 {
        return d.status;
    }
    let output = Some(rt::bundle::Stream {
        handle: d.a1 as u64,
        tty: false,
    });
    // (and its working directory is this program's own: the directory's connection and its path, as a C program hands them on)
    let (Some(dir), Some(path)) = (native::cwd(), native::cwd_path()) else {
        return -6;
    };
    let d = sys::handle_duplicate(dir, Rights::SAME.0);
    if d.status != 0 {
        return d.status;
    }
    let cwd = Some((&path[..], d.a1 as u64));
    let Ok(bundle) = rt::bundle::standard([None, output, output], cwd) else {
        return -5;
    };
    let mut hs = [bundle, 0, 0];
    let mut n = 1;
    if let Some(r) = registration.as_mut() {
        hs[1] = r.take_conn();
        hs[2] = r.take_token();
        n = 3;
    }
    let w = sys::channel_write(ch, msg.as_ptr(), msg.len(), hs.as_ptr(), n);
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

/// `probe opens <name> <count> <r|rw>` (STR17): the client's half of an open. Say `ready`, wait for a byte on STDIN, then open `name` (in the working directory) up to `count` times,
/// keeping the **stream** each open made (in this program's own job: that is where an open's object is) and closing the connection at once, so that the server's connection limit is
/// never what stops it. Say `opened <n> refused <status>` (the status that stopped it, 0 if none did), then hold the streams until STDIN closes.
fn opens(p: &prog::Prog) -> i32 {
    let arg = |i: usize| p.args().get(i).map(|a| &a[..]);
    let (Some(name), Some(count), Some(mode)) = (arg(1), arg(2), arg(3)) else {
        return 2;
    };
    let count: usize = core::str::from_utf8(count)
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    // a name that begins `t:` is opened with TRUNCATE (the server's part of an open that is then refused its stream is seen in the file's size)
    let (name, flags) = match name.strip_prefix(b"t:") {
        Some(n) => (n, proto::file::flags::TRUNCATE),
        None => (name, 0),
    };
    let want = if mode == b"rw" {
        rights::READ | rights::WRITE
    } else {
        rights::READ
    };
    let Some(cwd) = native::cwd() else {
        return 1;
    };
    let mut dir = Fs::new(cwd);
    // (one open before `ready`: the C library keeps an object it makes at a program's first, and the test counts its job's objects from then on)
    if let Ok(f) = dir.open(name, 0, want) {
        sys::handle_close(f.stream);
        sys::handle_close(f.ch);
    }
    if let Err(c) = p.out(b"ready\n") {
        return c;
    }
    let mut go = [0u8; 1];
    if native::read(prog::STDIN, &mut go) != Ok(1) {
        return 3;
    }
    let mut streams = alloc::vec::Vec::new();
    let end = loop {
        if streams.len() >= count {
            break 0;
        }
        match dir.open(name, flags, want) {
            Ok(f) => {
                streams.push(f.stream);
                sys::handle_close(f.ch);
            }
            Err(e) => break e.status(),
        }
    };
    if let Err(c) = p.out(format!("opened {} refused {}\n", streams.len(), end).as_bytes()) {
        return c;
    }
    wait_for_end_of_input();
    for s in streams {
        sys::handle_close(s);
    }
    0
}

/// `probe pwd <name>` (OT7): the working directory's path, then what the relative path `name` holds.
fn pwd(p: &prog::Prog) -> i32 {
    let Some(name) = p.args().get(1) else {
        return 2;
    };
    let (Some(mut path), Ok(data)) = (native::cwd_path(), p.read_file(name)) else {
        return 1;
    };
    path.push(b'\n');
    match p.out(&path).and_then(|()| p.out(&data)) {
        Ok(()) => 0,
        Err(c) => c,
    }
}

fn wait_for_end_of_input() {
    let mut b = [0u8; 8];
    while let Ok(n) = native::read(prog::STDIN, &mut b) {
        if n == 0 {
            break;
        }
    }
}

/// `probe fd <n>` (OT2): write a line to descriptor `n`, which the starter put there.
fn descriptor(p: &prog::Prog) -> i32 {
    let Some(n) = p
        .args()
        .get(1)
        .and_then(|a| core::str::from_utf8(a).ok())
        .and_then(|a| a.parse::<i32>().ok())
    else {
        return 2;
    };
    match native::write_all(n, format!("written to {n}\n").as_bytes()) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

fn accounts(p: &prog::Prog) -> i32 {
    match p.args().get(1).map(|a| &a[..]) {
        Some(b"once") => return accounts_once(p, false),
        Some(b"child") => return accounts_once(p, true),
        _ => {}
    }
    // (a start by the launcher gives the directory as the entry `/`, which is in an account the launcher made; else the working directory)
    let Some(cwd) = p.env.namespace(b"/").or_else(native::cwd) else {
        return 1;
    };
    let mut dir = Fs::new(cwd);
    let mut held = alloc::vec::Vec::new();
    let end = loop {
        match dir.clone_conn(rights::READ | rights::ENUMERATE) {
            Ok(c) => held.push(c),
            Err(e) => break e.status(),
        }
        if held.len() > 1000 {
            break 0;
        }
    };
    if let Err(c) = p.out(format!("clones {} refused {}\n", held.len(), end).as_bytes()) {
        return c;
    }
    wait_for_end_of_input();
    for c in held {
        c.close();
    }
    0
}

/// `probe sock <mount> <name>` (SKT6): bind a socket node `name` in the directory the program's namespace has at `mount` (`/run`, `/tmp`), with a channel's write end, then reach it
/// with a connect, try to open it, and bind the name again; one line for each, with the status the system answered. The owner's end of the channel stays open until the program ends.
fn sock(p: &prog::Prog) -> i32 {
    let (Some(mount), Some(name)) = (p.args().get(1), p.args().get(2)) else {
        return match p.out(b"usage: probe sock <mount> <name>\n") {
            Ok(()) => 2,
            Err(c) => c,
        };
    };
    let shown = alloc::string::String::from_utf8_lossy(mount).into_owned();
    let Some(h) = p.env.namespace(mount) else {
        return match p.out(format!("probe: no {shown} in this namespace\n").as_bytes()) {
            Ok(()) => 1,
            Err(c) => c,
        };
    };
    let mut dir = Fs::new(h);
    let c = sys::channel_create();
    if c.status != 0 {
        return 1;
    }
    let (mine, theirs) = (c.a1 as u64, c.a2 as u64);
    let made = code(dir.mksock(name, 0o640, proto::file::sock::STREAM, 0, theirs));
    let reached = match dir.connsock(name) {
        Ok((ty, h)) => {
            sys::handle_close(h);
            format!("0 type {ty}")
        }
        Err(e) => format!("{}", i32::from(e)),
    };
    let opened = code(dir.open(name, 0, rights::READ).map(Fs::close));
    let again = {
        let c = sys::channel_create();
        if c.status != 0 {
            -1
        } else {
            sys::handle_close(c.a1 as u64);
            code(dir.mksock(name, 0o600, proto::file::sock::STREAM, 0, c.a2 as u64))
        }
    };
    let lines = [
        format!(
            "mksock {shown}/{}: {made}\n",
            alloc::string::String::from_utf8_lossy(name)
        ),
        format!("connsock: {reached}\n"),
        format!("open: {opened}\n"),
        format!("mksock again: {again}\n"),
    ];
    for l in &lines {
        if let Err(c) = p.out(l.as_bytes()) {
            return c;
        }
    }
    sys::handle_close(mine);
    0
}

/// `probe start` (DL8): start the boot image's dynamic `bin/dyntest` with each of `rt::spawn`'s one-shot calls, as the daemons that start programs from the
/// boot image do. This process was given no interpreter of its own (`rt::spawn::set_interpreter` is never called here), only the image in `Role::BootImage`,
/// a loader service to pass on and its own output. One line for each start, after the child's output: `exit <code>`, or `refused` (`BadElf`).
fn start_dynamic(p: &prog::Prog) -> i32 {
    use proto::startup::{Role, Startup};
    use rt::abi::rights::Rights;
    use rt::spawn::SpawnError;
    let (Some(bi), Some(ld)) = (
        p.env.handle(Role::BootImage),
        p.env.handle(Role::LoaderService),
    ) else {
        return 2;
    };
    let Some(image) = rt::spawn::boot_entry(bi, b"bin/dyntest") else {
        return 3;
    };
    for exact in [false, true] {
        let Some(out) = native::socket_handle(prog::STDOUT) else {
            return 4;
        };
        let d = sys::handle_duplicate(out, Rights::SAME.0);
        if d.status != 0 {
            return 5;
        }
        let out = Some(rt::bundle::Stream {
            handle: d.a1 as u64,
            tty: false,
        });
        let Ok(bundle) = rt::bundle::standard([None, out, out], None) else {
            return 6;
        };
        let Ok(service) = rt::ldsvc::clone_of(ld, 0) else {
            return 7;
        };
        let Ok(s) = Startup::with(
            &[b"dyntest", b"hello"],
            &[],
            &[],
            &[(Role::Descriptors, 0), (Role::LoaderService, 1)],
        ) else {
            return 8;
        };
        let Ok(bytes) = s.encode_inline() else {
            return 9;
        };
        let started = if exact {
            image.spawn_exact(&bytes, &[bundle, service], 0)
        } else {
            image.spawn(&bytes, &[bundle, service])
        };
        let line = match started {
            Ok(h) => {
                let w =
                    sys::object_wait(h, rt::abi::signals::TERMINATED, sys::clock_get() + 30_000);
                let code = sys::process_exit_code(h).a1 as i64;
                sys::handle_close(h);
                if w.status != 0 {
                    return 10;
                }
                format!("exit {code}\n")
            }
            Err(SpawnError::BadElf) => alloc::string::String::from("refused\n"),
            Err(_) => return 11,
        };
        if let Err(c) = p.out(line.as_bytes()) {
            return c;
        }
    }
    0
}

/// `probe stored <path>` (DL9 9A): start the stored `dyncat` of the boot image in `Role::BootImage` on `path`, with this process's `/` and streams. As in
/// `probe start`, no interpreter is held here, so the program runs under that image's `lib/libos.so`: the suite chooses the library by the image it
/// gives. The answer is the program's exit status (100 and up: it was not run).
fn stored(p: &prog::Prog) -> i32 {
    use proto::startup::{Role, Startup};
    use rt::abi::rights::Rights;
    let (Some(bi), Some(root), Some(path)) = (
        p.env.handle(Role::BootImage),
        p.env.namespace(b"/"),
        p.args().get(1),
    ) else {
        return 100;
    };
    let Some(image) = rt::spawn::boot_entry(bi, b"lib/variant/dyncat") else {
        return 101;
    };
    let mut streams = [None, None, None];
    let Some(h) = native::socket_handle(prog::STDOUT) else {
        return 102;
    };
    for stream in streams.iter_mut().skip(1) {
        let d = sys::handle_duplicate(h, Rights::SAME.0);
        if d.status != 0 {
            return 103;
        }
        *stream = Some(rt::bundle::Stream {
            handle: d.a1 as u64,
            tty: false,
        });
    }
    let dir = sys::handle_duplicate(root, Rights::SAME.0);
    if dir.status != 0 {
        return 104;
    }
    let Ok(bundle) = rt::bundle::standard(streams, None) else {
        return 105;
    };
    let Ok(s) = Startup::with(
        &[b"dyncat", path],
        &[],
        &[(b"/", 1)],
        &[(Role::Descriptors, 0)],
    ) else {
        return 106;
    };
    let Ok(bytes) = s.encode_inline() else {
        return 107;
    };
    let Ok(h) = image.spawn(&bytes, &[bundle, dir.a1 as u64]) else {
        return 108;
    };
    let w = sys::object_wait(h, rt::abi::signals::TERMINATED, sys::clock_get() + 30_000);
    let code = sys::process_exit_code(h).a1 as i32;
    sys::handle_close(h);
    if w.status != 0 {
        return 109;
    }
    code
}

/// `probe dyncat <path>` (DL9 9A): the static negative control. This is `tests/dyncat/dyncat.c` of this build, linked into `probe` with the C library, so
/// it carries the file protocol itself. The answer is its exit status (99: built without a C compiler).
fn dyncat(p: &prog::Prog) -> i32 {
    #[cfg(have_c)]
    {
        extern "C" {
            fn dyncat_main(argc: core::ffi::c_int, argv: *const *const u8) -> core::ffi::c_int;
        }
        let Some(path) = p.args().get(1) else {
            return 100;
        };
        let mut path = path.to_vec();
        path.push(0);
        let argv = [c"dyncat".as_ptr().cast(), path.as_ptr(), core::ptr::null()];
        // SAFETY: `argv` is two NUL-terminated strings, which live through the call, and a null.
        unsafe { dyncat_main(2, argv.as_ptr()) }
    }
    #[cfg(not(have_c))]
    {
        let _ = p;
        99
    }
}

prog::entry!(run);

fn run() -> i32 {
    let p = match prog::start() {
        Ok(p) => p,
        Err(c) => return c,
    };
    // (OT6) `probe one <label>`: what `ctest onetable child <label>` does, for a Rust program (`libc/tests/c/onetable.c`)
    if p.args().first().map(|a| &a[..]) == Some(&b"one"[..]) {
        let label = p.args().get(1).map_or(&b"?"[..], |a| &a[..]);
        let mut line = label.to_vec();
        line.extend_from_slice(if native::isatty(prog::STDOUT) {
            b" tty=1\n"
        } else {
            b" tty=0\n"
        });
        return match p.out(&line) {
            Ok(()) => 0,
            Err(_) => 3,
        };
    }
    if p.args().first().map(|a| &a[..]) == Some(&b"start"[..]) {
        return start_dynamic(&p);
    }
    if p.args().first().map(|a| &a[..]) == Some(&b"stored"[..]) {
        return stored(&p);
    }
    if p.args().first().map(|a| &a[..]) == Some(&b"dyncat"[..]) {
        return dyncat(&p);
    }
    if p.args().first().map(|a| &a[..]) == Some(&b"fd"[..]) {
        return descriptor(&p);
    }
    if p.args().first().map(|a| &a[..]) == Some(&b"sock"[..]) {
        return sock(&p);
    }
    // `probe accounts` (the suite's launcher test): clone the working directory until the server refuses, say how far it got, then
    // stay (holding it all) until the input closes. The launcher gave this directory its own account, so the count is that
    // account's limit, whatever the server's pool is.
    if p.args().first().map(|a| &a[..]) == Some(&b"accounts"[..]) {
        return accounts(&p);
    }
    if p.args().first().map(|a| &a[..]) == Some(&b"opens"[..]) {
        return opens(&p);
    }
    if p.args().first().map(|a| &a[..]) == Some(&b"pwd"[..]) {
        return pwd(&p);
    }
    let Some(cwd) = native::cwd() else {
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
    // creating a file needs rights a read-only working directory's connection does not have (0 where it may be written, OD495)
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
