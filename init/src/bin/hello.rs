//! A small program that uses the runtime: it starts as the other commands do, grows the heap,
//! prints its arguments to standard output and copies standard input to it until the end. The exit
//! code is the number of arguments (or a negative code for a bad or missing startup message).
#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use oslibc::native;
use proto::startup::Role;
use rt::io;

#[path = "../prog.rs"]
mod prog;

prog::entry!(run);

/// Write to standard output; false: it could not be written.
fn say(bytes: &[u8]) -> bool {
    native::write_all(prog::STDOUT, bytes).is_ok()
}

/// Read from standard input.
fn hear(buf: &mut [u8]) -> Result<usize, i32> {
    native::read(prog::STDIN, buf)
}

/// This program's connection to the process server (0: none), for [`send_spawn`].
static PROCESS: AtomicU64 = AtomicU64::new(0);

/// A spawn request (`proto::spawn`) on `ch`: the program `hello` with `args`, its standard input `stdin` and its output and errors `out` (duplicated here;
/// the duplicates go in the request's descriptor bundle), and, for strings over the inline limit, the VMO they are in (T377: the caller's own, whatever backs
/// it). Sent, not waited for.
fn send_spawn(
    ch: u64,
    txid: u32,
    args: &[&[u8]],
    stdin: u64,
    out: u64,
    strings: Option<u64>,
) -> bool {
    use rt::abi::rights::Rights;
    // (SGN6) the child is registered before the shell is asked: the shell starts nothing that has no PID
    let process = PROCESS.load(Ordering::Relaxed);
    let Ok(mut registration) = rt::pid::register((process != 0).then_some(process)) else {
        return false;
    };
    let Ok(enc) =
        proto::spawn::encode_registered(txid, b"hello", args, &[], true, registration.is_some())
    else {
        return false;
    };
    let (head, _) = match enc {
        proto::spawn::Encoded::Inline(b) => (b, falloc::FVec::new()),
        proto::spawn::Encoded::Split { head, strings } => (head, strings),
    };
    let end = |h: u64, way: u32| {
        let rights = way | Rights::WAIT.0 | Rights::TRANSFER.0 | Rights::DUPLICATE.0;
        let d = rt::sys::handle_duplicate(h, rights | Rights::INSPECT.0);
        (d.status == 0).then_some(rt::bundle::Stream {
            handle: d.a1 as u64,
            tty: false,
        })
    };
    let (Some(input), Some(output)) = (end(stdin, Rights::READ.0), end(out, Rights::WRITE.0))
    else {
        return false;
    };
    // (one stream at 1 and 2: one description)
    let Ok(bundle) = rt::bundle::standard([Some(input), Some(output), Some(output)], None) else {
        return false;
    };
    let mut hs = [0u64; proto::spawn::MAX_HANDLES];
    hs[0] = bundle;
    let mut n = 1;
    if let Some(r) = registration.as_mut() {
        hs[n] = r.take_conn();
        hs[n + 1] = r.take_token();
        n += 2;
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

/// OT6 `hello badspawn`: two requests to the shell (`spawn`) that no library writes. One with no bundle: the program is started and writes to its dead ends. One
/// in the old shape, three handles for the standard streams: refused, and the handles are closed (the other end of their socket says so). The shell ends the
/// channel after the second.
fn bad_spawn(spawn: u64) -> i32 {
    let process = PROCESS.load(Ordering::Relaxed);
    let request = |txid: u32, extra: &[u64]| -> bool {
        let Ok(mut registration) = rt::pid::register((process != 0).then_some(process)) else {
            return false;
        };
        let Ok(proto::spawn::Encoded::Inline(head)) = proto::spawn::encode_registered(
            txid,
            b"hello",
            &[b"hello", b"args", b"child", b"bare"],
            &[],
            false,
            registration.is_some(),
        ) else {
            return false;
        };
        let mut hs = [0u64; 5];
        let mut n = extra.len();
        hs[..n].copy_from_slice(extra);
        if let Some(r) = registration.as_mut() {
            hs[n] = r.take_conn();
            hs[n + 1] = r.take_token();
            n += 2;
        }
        rt::sys::channel_write(spawn, head.as_ptr(), head.len(), hs.as_ptr(), n).status == 0
    };
    if !request(1, &[]) {
        return 81;
    }
    let Some((status, child)) = spawn_reply(spawn) else {
        return 82;
    };
    let w = rt::sys::object_wait(
        child,
        rt::abi::signals::TERMINATED,
        rt::sys::clock_get() + 60_000,
    );
    if w.status != 0 {
        return 83;
    }
    let code = rt::sys::process_exit_code(child).a1 as i64;
    say(alloc::format!("no bundle: status {status}, exit {code}\n").as_bytes());
    let s = rt::sys::socket_create();
    let (ours, theirs) = (s.a1 as u64, s.a2 as u64);
    let mut streams = [theirs; 3];
    for h in streams.iter_mut().skip(1) {
        *h = rt::sys::handle_duplicate(theirs, rt::abi::rights::Rights::SAME.0).a1 as u64;
    }
    if !request(2, &streams) {
        return 84;
    }
    let refused =
        matches!(spawn_reply(spawn), Some((st, 0)) if st == proto::file::status::BAD_REQUEST);
    let closed = rt::sys::object_wait(
        ours,
        rt::abi::signals::PEER_CLOSED,
        rt::sys::clock_get() + 60_000,
    )
    .status
        == 0;
    say(alloc::format!(
        "stream handles: {}, {}\n",
        if refused { "refused" } else { "not refused" },
        if closed { "closed" } else { "held" }
    )
    .as_bytes());
    0
}

/// A relocated pointer to this: DL2 puts the pointer in RELRO (`.data.rel.ro`).
static RELRO_TARGET: u8 = 7;
static RELRO_WORD: &u8 = &RELRO_TARGET;

/// DL4 `hello relro`: this program tries to make its own RELRO page writable and stores to it. It is meant to be refused the first and to fault at the
/// second; a protection that is allowed and a store that returns are said.
fn relro() -> i32 {
    // (the optimiser is not to know what is there)
    let at = core::hint::black_box(core::ptr::addr_of!(RELRO_WORD)) as u64;
    let me = rt::sys::process_self();
    // (PF_R | PF_W)
    let r = rt::sys::process_protect(me.a1 as u64, at & !4095, 4096, 1 | 2);
    let said: &[u8] = if r.status == rt::abi::status::Status::AccessDenied.code() {
        b"relro: protect refused\n"
    } else {
        b"relro: protect not refused\n"
    };
    say(said);
    // SAFETY: a store the program means to be a fault: the page is read-only, and if it were not, the word is this program's own static, which nothing
    // reads again.
    unsafe { core::ptr::write_volatile(at as *mut usize, 0) };
    say(b"relro: stored\n");
    0
}

/// T377 `hello shellpager`: the shell serves a program whose pager stalls without holding up another. This program asks the shell for a program that will, once
/// told, ask it for another (`peer`), then asks it itself for a program with 4,000 arguments whose strings are in a VMO of **its own pager**, no page supplied;
/// when the shell has asked the pager (it waits for it with a read request charged to this program, and has no thread), it tells the peer to go. The peer's request is served at once (its answer
/// is what this program reads from the peer's output) and only then does this program supply the pages: the shell answers, the child is given every argument.
fn shell_pager(spawn: u64, stdout: u64) -> i32 {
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
        p_in_r,
        p_out_w,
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
    let Ok(Held {
        pager,
        pch,
        pv,
        src,
        pages,
        a_in_w,
        a_out_r,
    }) = ask_with_pager_strings(spawn)
    else {
        return 83;
    };
    // the shell asks the pager (it is reading the strings with read requests charged to this program, and has no thread for it)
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
        r_in_r,
        c_out_w,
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

/// What a request with strings in a VMO of this program's own pager holds (see [`ask_with_pager_strings`]).
struct Held {
    pager: u64,
    pch: u64,
    pv: u64,
    src: u64,
    pages: u64,
    a_in_w: u64,
    a_out_r: u64,
}

/// Ask the shell (`spawn`) for `hello args child t` with 4,000 arguments whose strings are in a VMO of **this program's own pager**, no page supplied: sent, not
/// waited for. The pager's request channel is `pch`; `src` holds the strings, to be supplied (`pager_supply(pager, pv, 0, pages * 4096, src, 0)`). `Err` is the
/// number to exit with.
fn ask_with_pager_strings(spawn: u64) -> Result<Held, i32> {
    use rt::abi::rights::Rights;
    let pair = |_: ()| {
        let s = rt::sys::socket_create();
        (s.a1 as u64, s.a2 as u64)
    };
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
        return Err(83);
    };
    let pages = strings.len().div_ceil(4096) as u64;
    let src = rt::sys::vmo_create_bytes(pages * 4096, 0, 0).a1 as u64;
    if rt::sys::vmo_write_all(src, 0, &strings) != 0 {
        return Err(84);
    }
    let pg = rt::sys::pager_create();
    let (pager, pch) = (pg.a1 as u64, pg.a2 as u64);
    let pv = rt::sys::pager_create_vmo(pager, 377, pages * 4096, 0).a1 as u64;
    // (STR22: a pager's VMO cannot be sent: what this program gives the shell is a File over it)
    let sent = rt::sys::file_create(
        pv,
        u64::from(Rights::READ.0 | Rights::TRANSFER.0 | Rights::INSPECT.0),
        0,
    )
    .a1 as u64;
    let (a_in_w, a_in_r) = pair(());
    let (a_out_r, a_out_w) = pair(());
    if !send_spawn(spawn, 2, &refs, a_in_r, a_out_w, Some(sent)) {
        return Err(85);
    }
    rt::sys::handle_close(a_in_r);
    rt::sys::handle_close(a_out_w);
    Ok(Held {
        pager,
        pch,
        pv,
        src,
        pages,
        a_in_w,
        a_out_r,
    })
}

/// Wait until the shell has asked the pager `pch` for a page (the request of [`ask_with_pager_strings`] is reading the strings).
fn wait_pager_asked(pch: u64) -> bool {
    rt::sys::object_wait(
        pch,
        rt::abi::signals::READABLE,
        rt::sys::clock_get() + 60_000,
    )
    .status
        == 0
}

/// The grandchild's output, after the strings were supplied and the shell answered: whether it was given every argument.
fn child_was_given_every_argument(spawn: u64, a_out_r: u64) -> bool {
    let Some((0, _child)) = spawn_reply(spawn) else {
        return false;
    };
    read_to_end(a_out_r).starts_with(b"t: argc 4004, envc 0, bytes 40010, fnv ")
}

/// AVR5 `hello shellpager hold [wait]`: asks the shell for a program whose strings are in a VMO of **its own pager**, says `held` once the shell has asked the pager (the
/// request is pending in the shell, which has no thread for it), and when told to go (a byte on its input) supplies the pages and says whether the program was
/// started with every argument (`ok`). With `wait` it ends when the other end of its output is closed (the answer never comes): a test closes it and sees what the shell held for
/// the request come back.
fn shell_pager_hold(spawn: u64, stdin: u64, stdout: u64, wait: bool) -> i32 {
    let Ok(h) = ask_with_pager_strings(spawn) else {
        return 83;
    };
    if !wait_pager_asked(h.pch) {
        return 86;
    }
    let _ = io::write_all(stdout, b"held\n");
    if wait {
        // (the shell's answer never comes: when the other end of this program's output is closed by a test, the program leaves the request, by closing its channel to the
        // shell, and stays, waiting for something that never happens, until it is ended with its job)
        let w = rt::sys::object_wait(
            stdout,
            rt::abi::signals::PEER_CLOSED,
            rt::sys::clock_get() + 60_000,
        );
        if w.status != 0 {
            return 77;
        }
        rt::sys::handle_close(spawn);
        let never = rt::sys::event_create();
        let _ = rt::sys::object_wait(
            never.a1 as u64,
            rt::abi::signals::READABLE,
            rt::sys::clock_get() + 60_000,
        );
        return 0;
    }
    let mut b = [0u8; 1];
    if !matches!(io::read(stdin, &mut b), Ok(1)) {
        return 91;
    }
    if rt::sys::pager_supply(h.pager, h.pv, 0, h.pages * 4096, h.src, 0).status != 0 {
        return 88;
    }
    let ok = child_was_given_every_argument(spawn, h.a_out_r);
    let _ = io::write_all(stdout, if ok { b"ok\n" } else { b"bad\n" });
    let _ = h.a_in_w;
    i32::from(!ok)
}

/// The most programs `hello shellpager many` holds at once (AVR5: the shell had a thread for each of 16 requests; it has none now).
const HELD: usize = 16;

/// AVR5 `hello shellpager many`: asks the shell for sixteen `hello shellpager hold` programs, each of which has a request pending in the shell on its own pager, says
/// `held: ...` when all sixteen say they are held, and when told to go (a line on its input) lets each go and reports whether every request was answered and every
/// program started with every argument. While it waits, the shell serves a seventeenth command and has made no thread for any of the sixteen.
fn shell_pager_many(spawn: u64, stdin: u64, stdout: u64) -> i32 {
    let pair = |_: ()| {
        let s = rt::sys::socket_create();
        (s.a1 as u64, s.a2 as u64)
    };
    let mut kids: Vec<(u64, u64)> = Vec::new();
    for i in 0..HELD {
        let (in_w, in_r) = pair(());
        let (out_r, out_w) = pair(());
        if !send_spawn(
            spawn,
            1 + i as u32,
            &[b"hello", b"shellpager", b"hold"],
            in_r,
            out_w,
            None,
        ) {
            return 81;
        }
        rt::sys::handle_close(in_r);
        rt::sys::handle_close(out_w);
        let Some((0, _)) = spawn_reply(spawn) else {
            return 82;
        };
        kids.push((in_w, out_r));
    }
    for &(_, out_r) in &kids {
        let mut line = [0u8; 5];
        if !matches!(io::read(out_r, &mut line), Ok(5)) || &line != b"held\n" {
            return 87;
        }
    }
    let _ = io::write_all(stdout, b"held: sixteen programs wait for their pagers\n");
    // (told to go by a line on its input: the terminal's line is taken whole, so that none of it is left for the shell)
    let mut b = [0u8; 1];
    loop {
        if !matches!(io::read(stdin, &mut b), Ok(1)) {
            return 91;
        }
        if b[0] == b'\n' {
            break;
        }
    }
    for &(in_w, _) in &kids {
        let _ = io::write_all(in_w, b"g");
    }
    let mut all_ok = true;
    for &(_, out_r) in &kids {
        all_ok &= read_to_end(out_r) == b"ok\n";
    }
    let _ = io::write_all(
        stdout,
        if all_ok {
            b"released: sixteen requests were answered, each program was given every argument\n"
                .as_slice()
        } else {
            b"released: not every request was answered with every argument\n".as_slice()
        },
    );
    i32::from(!all_ok)
}

/// AVR5 `hello aread`: a read request (`rt::aread::Reader`) on a VMO of this program's own pager that nobody supplies, charged to this program's own job. It says `start`
/// (before the request, and waits for a byte: the parent has read the job's figures), `ready` (once the pager has been asked: the request is pending), and then does what its input says: `c` drops the reader (the cancel: the request is
/// closed, and says `cancelled`), `x` ends the program with the request still pending (the kernel cancels it with the process). No thread is made.
fn aread_request() -> i32 {
    let pg = rt::sys::pager_create();
    let (pager, pch) = (pg.a1 as u64, pg.a2 as u64);
    let vmo = rt::sys::pager_create_vmo(pager, 7, 65536, 0).a1 as u64;
    // (the heap has grown to hold the reader's buffer before the figures are read)
    drop(alloc::vec![0u8; 65536]);
    say(b"start\n");
    // (the parent reads the job's figures now, and sends a byte when it has)
    let mut c = [0u8; 1];
    if !matches!(hear(&mut c), Ok(1)) {
        return 74;
    }
    let Ok(sink) = rt::aread::Sink::to_vec(65536) else {
        return 70;
    };
    let Ok(reader) = rt::aread::Reader::start(vmo, 0, 65536, 0, sink) else {
        return 71;
    };
    if !wait_pager_asked(pch) {
        return 72;
    }
    say(b"ready\n");
    if !matches!(hear(&mut c), Ok(1)) {
        return 73;
    }
    if c[0] == b'x' {
        core::mem::forget(reader);
        return 0;
    }
    drop(reader);
    say(b"cancelled\n");
    // (the parent reads the job's figures now; the end of this input ends the program)
    let _ = hear(&mut c);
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
    // (STR22: a pager's VMO cannot be sent: what this program gives the shell is a File over it)
    let sent = rt::sys::file_create(
        pv,
        u64::from(Rights::READ.0 | Rights::TRANSFER.0 | Rights::INSPECT.0),
        0,
    )
    .a1 as u64;
    let s = rt::sys::socket_create();
    let o = rt::sys::socket_create();
    if !send_spawn(spawn, 2, &refs, s.a1 as u64, o.a2 as u64, Some(sent)) {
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

/// `hello trace`: a panic three calls deep, whose `##TRACE` line must name all three (`scripts/os_boot_test.py`).
#[inline(never)]
fn trace_one(n: usize) -> i32 {
    trace_two(n) + core::hint::black_box(1)
}

#[inline(never)]
fn trace_two(n: usize) -> i32 {
    trace_three(n) + core::hint::black_box(2)
}

#[inline(never)]
fn trace_three(n: usize) -> i32 {
    assert!(core::hint::black_box(n) == 0, "a panic three calls deep");
    0
}

fn run() -> i32 {
    let env = match prog::start() {
        Ok(p) => p.env,
        Err(c) => return c,
    };
    if env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"trace") {
        return trace_one(env.startup.args.len());
    }
    PROCESS.store(env.handle(Role::Process).unwrap_or(0), Ordering::Relaxed);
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
                &b"__OS_RLIMIT_NOFILE="[..],
                // (the shell says where each program it starts itself is; a program's own program has what its starter put there)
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
        return if say(line.as_bytes()) { 0 } else { 91 };
    }
    // (OT6) `hello badspawn`: see `bad_spawn`
    if env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"badspawn") {
        let Some(spawn) = env.handle(Role::ServiceSpawn) else {
            return 80;
        };
        return bad_spawn(spawn);
    }
    // (DL4) `hello relro`: see `relro`
    if env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"relro") {
        return relro();
    }
    // (AVR5) `hello aread`: see `aread_request`
    if env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"aread") {
        return aread_request();
    }
    // (T377, AVR5) `hello shellpager [peer|hold|many|gone]`: see `shell_pager`
    if env.startup.args.get(1).map(|a| a.as_slice()) == Some(b"shellpager") {
        let Some(spawn) = env.handle(Role::ServiceSpawn) else {
            return 80;
        };
        // (these give and wait on the kernel objects themselves: the program's input and output are the sockets behind descriptors 0 and 1)
        let (Some(stdin), Some(stdout)) = (
            native::socket_handle(prog::STDIN),
            native::socket_handle(prog::STDOUT),
        ) else {
            return 3;
        };
        let mode = env.startup.args.get(2).map(|a| a.as_slice());
        return if mode == Some(b"peer") {
            shell_pager_peer(spawn, stdin, stdout)
        } else if mode == Some(b"hold") {
            shell_pager_hold(
                spawn,
                stdin,
                stdout,
                env.startup.args.get(3).map(|a| a.as_slice()) == Some(b"wait"),
            )
        } else if mode == Some(b"many") {
            shell_pager_many(spawn, stdin, stdout)
        } else if mode == Some(b"gone") {
            shell_pager_gone(spawn, stdout)
        } else {
            shell_pager(spawn, stdout)
        };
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
        say(line.as_bytes());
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
    if !say(line.as_bytes()) {
        return 91;
    }
    let mut buf = [0u8; 256];
    loop {
        match hear(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if !say(&buf[..n]) {
                    return 92;
                }
            }
            Err(_) => return 93,
        }
    }
    env.startup.args.len() as i32
}
