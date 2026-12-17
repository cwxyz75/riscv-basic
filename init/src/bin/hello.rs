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

/// A spawn request (`proto::spawn`) on `ch`: the program `hello` with `args`, standard input, output and error as given (duplicated here; the shell is passed
/// the duplicates), and, for strings over the inline limit, the VMO they are in (T377: the caller's own, whatever backs it). Sent, not waited for.
fn send_spawn(ch: u64, txid: u32, args: &[&[u8]], streams: [u64; 3], strings: Option<u64>) -> bool {
    let Ok(enc) = proto::spawn::encode(txid, b"hello", args, &[]) else {
        return false;
    };
    let (head, _) = match enc {
        proto::spawn::Encoded::Inline(b) => (b, Vec::new()),
        proto::spawn::Encoded::Split { head, strings } => (head, strings),
    };
    let mut hs = [0u64; 4];
    let mut n = 0;
    for (i, &h) in streams.iter().enumerate() {
        let rights = if i == 0 {
            rt::abi::rights::Rights::READ.0
        } else {
            rt::abi::rights::Rights::WRITE.0
        } | rt::abi::rights::Rights::WAIT.0
            | rt::abi::rights::Rights::TRANSFER.0;
        let d = rt::sys::handle_duplicate(h, rights);
        if d.status != 0 {
            return false;
        }
        hs[n] = d.a1 as u64;
        n += 1;
    }
    if let Some(v) = strings {
        hs[n] = v;
        n += 1;
    }
    rt::sys::channel_write(ch, head.as_ptr(), head.len(), hs.as_ptr(), n).status == 0
}

/// The reply to request `txid`: its status and the process handle that came with it (0 if none). Waits for the reply (the shell answers a request it can serve).
fn spawn_reply(ch: u64) -> Option<(i32, u64)> {
    let w = rt::sys::object_wait(
        ch,
        rt::abi::signals::READABLE | rt::abi::signals::PEER_CLOSED,
        rt::sys::clock_get() + 60_000,
    );
    if w.status != 0 {
        return None;
    }
    let mut b = [0u8; 16];
    let mut h = [0u64; 1];
    let r = rt::sys::channel_read(ch, b.as_mut_ptr(), b.len(), h.as_mut_ptr(), 1);
    if r.status != 0 {
        return None;
    }
    let (_, status, _) = proto::spawn::decode_reply(&b[..r.a1])?;
    Some((status, if r.a2 == 1 { h[0] } else { 0 }))
}

fn read_to_end(h: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    while let Ok(n) = io::read(h, &mut buf) {
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    out
}

/// T377 `hello shellpager`: the shell serves a program whose pager stalls without holding up another. This program asks the shell for a program that will, once
/// told, ask it for another (`peer`), then asks it itself for a program with 4,000 arguments whose strings are in a VMO of **its own pager**, no page supplied;
/// when the shell has asked the pager (it waits for it in a thread of its own), it tells the peer to go. The peer's request is served at once (its answer
/// is what this program reads from the peer's output) and only then does this program supply the pages: the shell answers, the child is given every argument.
fn shell_pager(spawn: u64, stdout: u64) -> i32 {
    use rt::abi::rights::Rights;
    let say = |m: &str| {
        let _ = io::write_all(stdout, m.as_bytes());
    };
    let pair = |_: ()| {
        let s = rt::sys::socket_create();
        (s.a1 as u64, s.a2 as u64)
    };
    // the peer: stdin ours to write, stdout ours to read
    let (p_in_w, p_in_r) = pair(());
    let (p_out_r, p_out_w) = pair(());
    if !send_spawn(
        spawn,
        1,
        &[b"hello", b"shellpager", b"peer"],
        [p_in_r, p_out_w, p_out_w],
        None,
    ) {
        return 81;
    }
    let Some((0, peer)) = spawn_reply(spawn) else {
        return 82;
    };
    rt::sys::handle_close(p_in_r);
    rt::sys::handle_close(p_out_w);
    // the request whose strings are in a VMO of this program's own pager
    let mut args: Vec<Vec<u8>> = alloc::vec![
        b"hello".to_vec(),
        b"args".to_vec(),
        b"child".to_vec(),
        b"t".to_vec()
    ];
    args.extend((0..4000).map(|_| b"0123456789".to_vec()));
    let refs: Vec<&[u8]> = args.iter().map(|a| a.as_slice()).collect();
    let Ok(proto::spawn::Encoded::Split { strings, .. }) =
        proto::spawn::encode(2, b"hello", &refs, &[])
    else {
        return 83;
    };
    let pages = strings.len().div_ceil(4096) as u64;
    let src = rt::sys::vmo_create_bytes(pages * 4096, 0, 0).a1 as u64;
    if rt::sys::vmo_write_all(src, 0, &strings) != 0 {
        return 84;
    }
    let pg = rt::sys::pager_create();
    let (pager, pch) = (pg.a1 as u64, pg.a2 as u64);
    let pv = rt::sys::pager_create_vmo(pager, 377, pages * 4096, 0).a1 as u64;
    let sent =
        rt::sys::handle_duplicate(pv, Rights::READ.0 | Rights::TRANSFER.0 | Rights::INSPECT.0).a1
            as u64;
    let (a_in_w, a_in_r) = pair(());
    let (a_out_r, a_out_w) = pair(());
    if !send_spawn(spawn, 2, &refs, [a_in_r, a_out_w, a_out_w], Some(sent)) {
        return 85;
    }
    rt::sys::handle_close(a_in_r);
    rt::sys::handle_close(a_out_w);
    // the shell asks the pager (it is reading the strings, in a thread of its own)
    let w = rt::sys::object_wait(
        pch,
        rt::abi::signals::READABLE,
        rt::sys::clock_get() + 60_000,
    );
    if w.status != 0 {
        return 86;
    }
    say("stalled: the shell asked this program's pager for a page\n");
    // the peer is told to go: its request must be served while this one waits
    let _ = io::write_all(p_in_w, b"g");
    let out = read_to_end(p_out_r);
    if !out.windows(21).any(|w| w == b"peer: served status 0") {
        return 87;
    }
    say("served meanwhile: another program's request, while this one waited for the pager\n");
    if rt::sys::pager_supply(pager, pv, 0, pages * 4096, src, 0).status != 0 {
        return 88;
    }
    let Some((status, child)) = spawn_reply(spawn) else {
        return 89;
    };
    let got = read_to_end(a_out_r);
    let every = got.starts_with(b"t: argc 4004, envc 0, bytes 40010, fnv ");
    let line = alloc::format!(
        "released: status {status}, {}\n",
        if every {
            "the child was given every argument".into()
        } else {
            // (what the child did say, for whoever reads a failure)
            alloc::format!(
                "the child was not given its arguments (it said {:?})",
                String::from_utf8_lossy(&got[..got.len().min(120)])
            )
        }
    );
    say(&line);
    let _ = (peer, child, a_in_w);
    if status == 0 && every {
        0
    } else {
        1
    }
}

/// `hello shellpager peer`: told to go by a byte on its input, it asks the shell for `hello args child peer` and says it was served.
fn shell_pager_peer(spawn: u64, stdin: u64, stdout: u64) -> i32 {
    let mut b = [0u8; 1];
    if !matches!(io::read(stdin, &mut b), Ok(1)) {
        return 91;
    }
    let (r_in_w, r_in_r) = {
        let s = rt::sys::socket_create();
        (s.a1 as u64, s.a2 as u64)
    };
    // (this program's own stdout has no DUPLICATE right, so it cannot be given on: the child gets a pipe of its own)
    let (c_out_r, c_out_w) = {
        let s = rt::sys::socket_create();
        (s.a1 as u64, s.a2 as u64)
    };
    let _ = c_out_r;
    if !send_spawn(
        spawn,
        1,
        &[b"hello", b"args", b"child", b"peer"],
        [r_in_r, c_out_w, c_out_w],
        None,
    ) {
        return 92;
    }
    let st = spawn_reply(spawn).map_or(-1, |(s, _)| s);
    let _ = r_in_w;
    let line = alloc::format!("peer: served status {st}\n");
    if io::write_all(stdout, line.as_bytes()).is_err() {
        return 93;
    }
    0
}

/// T377 `hello offload <strings|image>`: a request thread (`rt::offload::Task`) that waits for a pager nobody serves is cancelled, and its thread and stack
/// go. The thread reads a pager's VMO as a server reads a client's strings (`strings`) or spawns from it as the launcher spawns from a client's image
/// (`image`). It says `ready` once the pager has been asked (the thread is waiting), cancels when a byte comes on its input and says `cancelled`.
fn offload_cancel(stdin: u64, stdout: u64, image: bool) -> i32 {
    let pg = rt::sys::pager_create();
    let (pager, pch) = (pg.a1 as u64, pg.a2 as u64);
    let vmo = rt::sys::pager_create_vmo(pager, 7, 65536, 0).a1 as u64;
    let task = rt::offload::Task::start(move |tok| {
        if image {
            let r = rt::spawn::ImageRef {
                vmo,
                offset: 0,
                len: 65536,
            };
            i32::from(r.spawn_exact_cancel(&[], &[], 0, tok).is_ok())
        } else {
            let mut b = alloc::vec![0u8; 65536];
            tok.read_all(vmo, 0, &mut b)
        }
    });
    let Ok(task) = task else {
        return 70;
    };
    let w = rt::sys::object_wait(
        pch,
        rt::abi::signals::READABLE,
        rt::sys::clock_get() + 30_000,
    );
    if w.status != 0 {
        return 71;
    }
    let _ = io::write_all(stdout, b"ready\n");
    let mut c = [0u8; 1];
    if !matches!(io::read(stdin, &mut c), Ok(1)) {
        return 72;
    }
    task.cancel();
    let _ = io::write_all(stdout, b"cancelled\n");
    // (the parent reads the job's thread count now; the end of this input ends the program)
    let _ = io::read(stdin, &mut c);
    0
}

/// `hello shellpager gone`: asks the shell for a program whose strings are in a VMO of this program's own pager, waits until the shell has asked the pager,
/// and closes the channel (the program leaves its request): the shell cancels the thread that waits and goes on.
fn shell_pager_gone(spawn: u64, stdout: u64) -> i32 {
    use rt::abi::rights::Rights;
    let mut args: Vec<Vec<u8>> = alloc::vec![
        b"hello".to_vec(),
        b"args".to_vec(),
        b"child".to_vec(),
        b"t".to_vec()
    ];
    args.extend((0..4000).map(|_| b"0123456789".to_vec()));
    let refs: Vec<&[u8]> = args.iter().map(|a| a.as_slice()).collect();
    let Ok(proto::spawn::Encoded::Split { .. }) = proto::spawn::encode(2, b"hello", &refs, &[])
    else {
        return 83;
    };
    let pg = rt::sys::pager_create();
    let (pager, pch) = (pg.a1 as u64, pg.a2 as u64);
    let pv = rt::sys::pager_create_vmo(pager, 377, 65536, 0).a1 as u64;
    let sent =
        rt::sys::handle_duplicate(pv, Rights::READ.0 | Rights::TRANSFER.0 | Rights::INSPECT.0).a1
            as u64;
    let s = rt::sys::socket_create();
    let o = rt::sys::socket_create();
    if !send_spawn(
        spawn,
        2,
        &refs,
        [s.a1 as u64, o.a2 as u64, o.a2 as u64],
        Some(sent),
    ) {
        return 85;
    }
    let w = rt::sys::object_wait(
        pch,
        rt::abi::signals::READABLE,
        rt::sys::clock_get() + 60_000,
    );
    if w.status != 0 {
        return 86;
    }
    rt::sys::handle_close(spawn);
    let _ = io::write_all(
        stdout,
        b"left: the request was dropped while the shell waited for the pager\n",
    );
    let _ = (pager, pv);
    0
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
        // (the strings' VMO was read and its handle closed: the value it had is no handle now. Nothing was made since that could have taken the value again)
        if env
            .strings_closed
            .is_some_and(|h| rt::sys::handle_basic(h).is_ok())
        {
            return 90;
        }
        let ours = |e: &[u8]| {
            [
                &b"STDIN="[..],
                b"STDOUT=",
                b"STDERR=",
                b"__OS_RLIMIT_NOFILE=",
                // (the shell says these of every program it starts: its pid, its parent's and its working directory)
                b"PID=",
                b"PPID=",
                b"PWD=",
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
    // (T377) `hello offload <strings|image>`: see `offload_cancel`
    if env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"offload") {
        return offload_cancel(
            stdin,
            stdout,
            env.startup.args.get(2).map(|a| a.as_slice()) == Some(b"image"),
        );
    }
    // (T377) `hello shellpager [peer|gone]`: see `shell_pager`
    if env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"shellpager") {
        let Some(spawn) = env.handle(Role::ServiceSpawn) else {
            return 80;
        };
        let mode = env.startup.args.get(2).map(|a| a.as_slice());
        return if mode == Some(b"peer") {
            shell_pager_peer(spawn, stdin, stdout)
        } else if mode == Some(b"gone") {
            shell_pager_gone(spawn, stdout)
        } else {
            shell_pager(spawn, stdout)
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
