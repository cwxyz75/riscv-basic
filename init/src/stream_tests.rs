//! The stream tests of the boot suite (STR1, OD394): the content size of a file VMO and the stream object (`stream_create`, `stream_readv`, `stream_writev`, `stream_seek`,
//! `stream_set_flags`), the append hold and the seek hold. Included by `suite.rs` as a child module, so that it can use the suite's helpers. Threads of one process stand for the
//! processes of the ticket's names where the kernel's path is the same (the VMO's family and the stream's record are the kernel's, not the process's).
use super::*;
use rt::abi::stream as ast;

const AT: u64 = ast::AT_SEEK;

/// A VMO of `pages` pages, resizable or not, with a content size of `size` bytes.
fn file(pages: u64, resizable: bool, size: u64) -> Result<u64, Detail> {
    let flags = if resizable {
        rt::abi::vmo_flags::RESIZABLE
    } else {
        0
    };
    let v = ok(sys::vmo_create_flags(pages, 0, flags), "vmo_create")?.a1 as u64;
    ok(sys::vmo_set_content_size(v, size), "the content size")?;
    Ok(v)
}

/// A stream with `flags` over `v`, its offset at 0.
fn stream(v: u64, flags: u64) -> Result<u64, Detail> {
    Ok(ok(sys::stream_create(v, flags, 0, 0), "stream_create")?.a1 as u64)
}

/// `bytes` bytes of the caller's memory, mapped read-write, filled with `fill`: the address.
fn buf_map(bytes: u64, fill: u8) -> Result<*mut u8, Detail> {
    let pages = bytes.div_ceil(4096);
    let v = vmo(pages)?;
    let at = ok(
        sys::process_map_anywhere(me()?, v, 0, pages * 4096, PF_R | PF_W),
        "map a buffer",
    )?
    .a1 as usize as *mut u8;
    // SAFETY: the pages were just mapped read-write for `bytes` bytes and nothing else uses them.
    unsafe { core::ptr::write_bytes(at, fill, bytes as usize) };
    Ok(at)
}

/// The content size of the file `s` is a stream of (its end).
fn end_of(s: u64) -> Result<u64, Detail> {
    Ok(ok(sys::stream_seek(s, ast::SEEK_END, 0), "seek to the end")?.a1 as u64)
}

/// The VMO topic of `v`.
fn vmo_info(v: u64) -> Result<rt::abi::info::VmoInfo, Detail> {
    let mut buf = [0u8; rt::abi::info::VmoInfo::BYTES];
    ok(
        sys::object_get_info(v, rt::abi::info::VMO, &mut buf),
        "the VMO topic",
    )?;
    Ok(rt::abi::info::VmoInfo::from_bytes(&buf))
}

/// The FILE topic of `f` (STR20).
fn file_info(f: u64) -> Result<rt::abi::info::FileInfo, Detail> {
    let mut buf = [0u8; rt::abi::info::FileInfo::BYTES];
    ok(
        sys::object_get_info(f, rt::abi::info::FILE, &mut buf),
        "the FILE topic",
    )?;
    Ok(rt::abi::info::FileInfo::from_bytes(&buf))
}

/// Read `n` bytes from the start of `s`'s file.
fn read_all(s: u64, n: usize) -> Result<Vec<u8>, Detail> {
    let mut out = vec![0u8; n];
    let mut got = 0usize;
    while got < n {
        let r = sys::stream_xfer(s, false, out[got..].as_mut_ptr(), n - got, got as u64);
        ensure_eq!(r.status, 0, "stream_readv");
        if r.a1 == 0 {
            break;
        }
        got += r.a1 as usize;
    }
    out.truncate(got);
    Ok(out)
}

/// The argument checks of every call of the stream family, in the order of SYSCALLS.md, and the content size's calls: the statuses of the reference.
pub fn stream_calls_check_their_arguments() -> Outcome {
    let root = root_job()?;
    let v = file(2, false, 100)?;
    let plain = vmo(1)?;
    let ev = event()?;
    let stale = 0xdead_beef_dead_beef;
    let nomanage = ok(
        sys::handle_duplicate(root, Rights::DUPLICATE.0 | Rights::INSPECT.0),
        "a job handle without MANAGE",
    )?
    .a1 as u64;
    let denies = job_denying(root, rt::abi::deny::STREAM)?;
    let noread = weaker(v, Rights::DUPLICATE.0 | Rights::WRITE.0 | Rights::INSPECT.0)?;
    let nowrite = weaker(v, Rights::DUPLICATE.0 | Rights::READ.0 | Rights::INSPECT.0)?;
    // stream_create
    for (what, a, want) in [
        ("no flags", [v, 0, 0, 0], S::InvalidArgs),
        ("an unknown flag", [v, 8 | ast::READ, 0, 0], S::InvalidArgs),
        ("a stale VMO", [stale, ast::READ, 0, 0], S::BadHandle),
        ("an event for a VMO", [ev, ast::READ, 0, 0], S::WrongType),
        (
            "READ without READ",
            [noread, ast::READ, 0, 0],
            S::AccessDenied,
        ),
        (
            "WRITE without WRITE",
            [nowrite, ast::WRITE, 0, 0],
            S::AccessDenied,
        ),
        ("a stale job", [v, ast::READ, 0, stale], S::BadHandle),
        ("an event for a job", [v, ast::READ, 0, ev], S::WrongType),
        (
            "a job without MANAGE",
            [v, ast::READ, 0, nomanage],
            S::AccessDenied,
        ),
        (
            "a job that denies streams",
            [v, ast::READ, 0, denies],
            S::AccessDenied,
        ),
        (
            "an offset past the user limit",
            [v, ast::READ, TOP + 1, 0],
            S::InvalidArgs,
        ),
    ] {
        ensure_eq!(
            st(sys::stream_create(a[0], a[1], a[2], a[3])),
            Some(want),
            "stream_create with {what}"
        );
    }
    // (STR18: every VMO has a content size from its creation: a plain VMO streams, READ and WRITE)
    let ps = stream(plain, ast::READ | ast::WRITE)?;
    sys::handle_close(ps);
    let s = stream(v, ast::READ | ast::WRITE)?;
    let ro = weaker(s, Rights::READ.0 | Rights::INSPECT.0)?;
    let wo = weaker(s, Rights::WRITE.0 | Rights::INSPECT.0)?;
    // stream_seek and stream_set_flags
    for (what, a, want) in [
        ("a stale stream", [stale, 0, 0], S::BadHandle),
        ("an event for a stream", [ev, 0, 0], S::WrongType),
        ("a whence the call does not know", [s, 3, 0], S::InvalidArgs),
        (
            "a position below 0",
            [s, ast::SEEK_SET, (-1i64) as u64],
            S::InvalidArgs,
        ),
    ] {
        ensure_eq!(
            st(sys::stream_seek(a[0], a[1], a[2] as i64)),
            Some(want),
            "stream_seek with {what}"
        );
    }
    ensure_eq!(
        st(sys::stream_set_flags(stale, 0)),
        Some(S::BadHandle),
        "stream_set_flags, stale"
    );
    ensure_eq!(
        st(sys::stream_set_flags(ev, 0)),
        Some(S::WrongType),
        "stream_set_flags, event"
    );
    ensure_eq!(
        st(sys::stream_set_flags(s, ast::READ)),
        Some(S::InvalidArgs),
        "stream_set_flags of a flag that is not APPEND"
    );
    ok(sys::stream_set_flags(s, ast::APPEND), "stream_set_flags")?;
    ok(sys::stream_set_flags(s, 0), "stream_set_flags off")?;
    // stream_readv and stream_writev: the record and its vector
    let mut b = [0u8; 8];
    let iov = [b.as_mut_ptr() as u64, 8u64];
    let good = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
    let bad_version = [2u64, iov.as_ptr() as u64, 1, 0];
    let too_many = [ast::ARGS_V1, iov.as_ptr() as u64, ast::IOV_MAX + 1, 0];
    let far = [ast::ARGS_V1, iov.as_ptr() as u64, 1, TOP + 1];
    for (what, h, args, size, want) in [
        ("a stale stream", stale, good.as_ptr(), 32, S::BadHandle),
        ("an event", ev, good.as_ptr(), 32, S::WrongType),
        (
            "a size that is not the record's",
            s,
            good.as_ptr(),
            24,
            S::InvalidArgs,
        ),
        (
            "a version the kernel does not know",
            s,
            bad_version.as_ptr(),
            32,
            S::InvalidArgs,
        ),
        (
            "a pointer that is not the caller's",
            s,
            0x10 as *const u64,
            32,
            S::InvalidArgs,
        ),
        ("too many buffers", s, too_many.as_ptr(), 32, S::TooBig),
        (
            "an offset past the user limit",
            s,
            far.as_ptr(),
            32,
            S::InvalidArgs,
        ),
    ] {
        ensure_eq!(
            st(sys::stream_readv(h, args, size)),
            Some(want),
            "stream_readv with {what}"
        );
        ensure_eq!(
            st(sys::stream_writev(h, args, size)),
            Some(want),
            "stream_writev with {what}"
        );
    }
    ensure_eq!(
        st(sys::stream_readv(wo, good.as_ptr(), 32)),
        Some(S::AccessDenied),
        "stream_readv on a stream without READ"
    );
    ensure_eq!(
        st(sys::stream_writev(ro, good.as_ptr(), 32)),
        Some(S::AccessDenied),
        "stream_writev on a stream without WRITE"
    );
    // vmo_set_content_size
    let nosize = weaker(v, Rights::DUPLICATE.0 | Rights::READ.0 | Rights::WRITE.0)?;
    for (what, h, bytes, want) in [
        ("a stale VMO", stale, 10, S::BadHandle),
        ("an event", ev, 10, S::WrongType),
        ("no RESIZE", nosize, 10, S::AccessDenied),
        (
            "a size past a VMO that cannot grow",
            v,
            2 * 4096 + 1,
            S::InvalidArgs,
        ),
        ("a size past the user limit", v, TOP + 1, S::InvalidArgs),
    ] {
        ensure_eq!(
            st(sys::vmo_set_content_size(h, bytes)),
            Some(want),
            "vmo_set_content_size with {what}"
        );
    }
    Ok(())
}

/// The content size is byte exact: it is what the VMO topic reports, a size is never adopted from what the VMO holds (a shrink keeps the bytes below it), a growth reads as zeros (the tail of the page the old end left
/// too, which held bytes a shrink forgot), the stream topic reports the stream's offset and flags.
pub fn a_content_size_is_byte_exact_and_a_regrowth_reads_zeros() -> Outcome {
    let v = vmo(2)?;
    let data = [0xabu8; 5000];
    ok(
        sys::vmo_write(v, 0, data.as_ptr(), data.len()),
        "write before the size",
    )?;
    ok(sys::vmo_set_content_size(v, 5000), "the first size")?;
    let s = stream(v, ast::READ | ast::WRITE)?;
    ensure_eq!(
        read_all(s, 6000)?,
        data.to_vec(),
        "the shrink from the VMO's own size kept the bytes below it"
    );
    ok(sys::vmo_set_content_size(v, 10), "shrink")?;
    ok(sys::vmo_set_content_size(v, 6000), "regrow")?;
    let got = read_all(s, 6000)?;
    ensure_eq!(got.len(), 6000, "the file is as long as its size");
    ensure!(
        got[..10].iter().all(|&b| b == 0xab),
        "the bytes below the shrink are kept"
    );
    ensure!(
        got[10..].iter().all(|&b| b == 0),
        "the bytes a shrink forgot read as zeros after a regrowth"
    );
    let info = vmo_info(v)?;
    ensure_eq!(info.content_size, 6000, "the VMO topic's content size");
    ensure!(info.modified_ns != 0, "the VMO topic's modification time");
    ok(sys::stream_seek(s, ast::SEEK_SET, 77), "seek")?;
    ok(sys::stream_set_flags(s, ast::APPEND), "append on")?;
    let mut buf = [0u8; rt::abi::info::StreamInfo::BYTES];
    ok(
        sys::object_get_info(s, rt::abi::info::STREAM, &mut buf),
        "the STREAM topic",
    )?;
    let si = rt::abi::info::StreamInfo::from_bytes(&buf);
    ensure_eq!(
        (si.flags, si.seek, si.content_size),
        (ast::READ | ast::WRITE | ast::APPEND, 77, 6000),
        "the STREAM topic"
    );
    // a write past the end leaves zeros in the gap
    let nine = [9u8; 4];
    let at = 8000u64;
    let iov = [nine.as_ptr() as u64, 4u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, at];
    let w = sys::stream_writev(s, args.as_ptr(), 32);
    // (APPEND is on: an append ignores the offset and lands at the end)
    ensure_eq!((w.status, w.a1), (0, 4), "an append");
    ensure_eq!(end_of(s)?, 6004, "the end after an append");
    ok(sys::stream_set_flags(s, 0), "append off")?;
    let w = sys::stream_writev(s, args.as_ptr(), 32);
    ensure_eq!((w.status, w.a1), (0, 4), "a write past the end");
    ensure_eq!(end_of(s)?, 8004, "the end after a write past it");
    let got = read_all(s, 8004)?;
    ensure!(
        got[6004..8000].iter().all(|&b| b == 0),
        "the gap reads as zeros"
    );
    Ok(())
}

static REC_ERR: AtomicU32 = AtomicU32::new(0);
static REC_STREAM: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
const REC_N: usize = 300;

/// Append `REC_N` records of 64 bytes, each of one byte (this thread's tag), written as two buffers of one call.
extern "C" fn appends_records(tag: usize) -> ! {
    let s = REC_STREAM[tag].load(Ordering::SeqCst);
    let a = [tag as u8 + 1; 24];
    let b = [tag as u8 + 1; 40];
    for _ in 0..REC_N {
        let iov = [a.as_ptr() as u64, 24u64, b.as_ptr() as u64, 40u64];
        let args = [ast::ARGS_V1, iov.as_ptr() as u64, 2, 0];
        let r = sys::stream_writev(s, args.as_ptr(), 32);
        if r.status != 0 || r.a1 != 64 {
            REC_ERR.store(1, Ordering::SeqCst);
        }
    }
    sys::thread_exit(0)
}

/// Two writers of one file append records of 64 bytes, each record two buffers of one `stream_writev`: every record is whole in the file, and the file holds them all.
pub fn two_processes_append_whole_records() -> Outcome {
    let v = file(1, true, 0)?;
    REC_ERR.store(0, Ordering::SeqCst);
    let mut ts = [0u64; 2];
    for (i, t) in ts.iter_mut().enumerate() {
        REC_STREAM[i].store(stream(v, ast::WRITE | ast::APPEND)?, Ordering::SeqCst);
        *t = new_thread(appends_records, i)?;
    }
    for &t in &ts {
        wait_signal(t, sig::TERMINATED, 60_000, "an appender ended")?;
        sys::handle_close(t);
    }
    ensure_eq!(
        REC_ERR.load(Ordering::SeqCst),
        0,
        "an append failed or was short"
    );
    let r = stream(v, ast::READ)?;
    ensure_eq!(
        end_of(r)?,
        (2 * REC_N * 64) as u64,
        "the file holds every record"
    );
    let all = read_all(r, 2 * REC_N * 64)?;
    let mut count = [0usize; 3];
    for rec in all.chunks(64) {
        ensure!(
            rec.iter().all(|&b| b == rec[0]) && (1..=2).contains(&rec[0]),
            "a record was split by another append"
        );
        count[rec[0] as usize] += 1;
    }
    ensure_eq!(
        (count[1], count[2]),
        (REC_N, REC_N),
        "records of each writer"
    );
    Ok(())
}

/// One stream shared by `handle_duplicate` and by a transfer through a channel: all names one offset and one set of flags.
pub fn a_stream_is_shared_by_dup_and_by_a_cloned_table() -> Outcome {
    let v = file(1, true, 0)?;
    let s = stream(v, ast::READ | ast::WRITE)?;
    let dup = ok(sys::handle_duplicate(s, Rights::SAME.0), "duplicate")?.a1 as u64;
    let hello = *b"hello";
    let world = *b" world";
    let w1 = sys::stream_xfer(s, true, hello.as_ptr() as *mut u8, 5, AT);
    let w2 = sys::stream_xfer(dup, true, world.as_ptr() as *mut u8, 6, AT);
    ensure_eq!(
        (w1.status, w1.a1, w2.status, w2.a1),
        (0, 5, 0, 6),
        "two writes through two names"
    );
    ensure_eq!(
        read_all(s, 11)?,
        b"hello world".to_vec(),
        "the second write went after the first"
    );
    // (the transfer makes a new handle for the same object: the offset is the stream's, not the handle's)
    let (a, b) = {
        let c = ok(sys::channel_create(), "channel_create")?;
        (c.a1 as u64, c.a2 as u64)
    };
    ok(
        sys::channel_write(a, b"x".as_ptr(), 1, [s].as_ptr(), 1),
        "send the stream",
    )?;
    let mut got = [0u64; 1];
    let mut byte = [0u8; 1];
    ok(
        sys::channel_read(b, byte.as_mut_ptr(), 1, got.as_mut_ptr(), 1),
        "receive it",
    )?;
    let moved = got[0];
    ok(
        sys::stream_seek(moved, ast::SEEK_SET, 0),
        "seek through the received handle",
    )?;
    let mut five = [0u8; 5];
    let r = sys::stream_xfer(dup, false, five.as_mut_ptr(), 5, AT);
    ensure_eq!(
        (r.status, r.a1, &five),
        (0, 5, b"hello"),
        "a read through the duplicate sees the seek"
    );
    ok(
        sys::stream_set_flags(dup, ast::APPEND),
        "set APPEND through the duplicate",
    )?;
    let mut buf = [0u8; rt::abi::info::StreamInfo::BYTES];
    ok(
        sys::object_get_info(moved, rt::abi::info::STREAM, &mut buf),
        "the STREAM topic",
    )?;
    ensure_eq!(
        rt::abi::info::StreamInfo::from_bytes(&buf).flags & ast::APPEND,
        ast::APPEND,
        "the flags are the stream's"
    );
    Ok(())
}

/// A write that fails midway says how much it wrote: a buffer that is not the caller's after good ones (the good bytes are written), a file that cannot grow (the bytes that fit, and
/// then a refusal), and a write with no byte to move answers the status.
pub fn a_write_that_fails_midway_reports_what_it_wrote() -> Outcome {
    let v = file(1, true, 0)?;
    let s = stream(v, ast::WRITE | ast::READ)?;
    let good = [7u8; 100];
    let iov = [good.as_ptr() as u64, 100u64, 0x10u64, 50u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 2, 0];
    let r = sys::stream_writev(s, args.as_ptr(), 32);
    ensure_eq!(
        (r.status, r.a1),
        (0, 100),
        "the good bytes before the bad buffer"
    );
    ensure_eq!(end_of(s)?, 100, "the file holds them");
    let iov = [0x10u64, 50u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
    ensure!(
        sys::stream_writev(s, args.as_ptr(), 32).status != 0,
        "a write with no byte to move answers a status"
    );
    ensure_eq!(end_of(s)?, 100, "and writes nothing");
    // a file that cannot grow: short at its end, then refused
    let f = file(1, false, 4000)?;
    let fs = stream(f, ast::WRITE)?;
    let bytes = [1u8; 300];
    let iov = [bytes.as_ptr() as u64, 300u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 4000];
    let r = sys::stream_writev(fs, args.as_ptr(), 32);
    ensure_eq!(
        (r.status, r.a1),
        (0, 96),
        "a write short at the end of a VMO that cannot grow"
    );
    let at_end = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 4096];
    let r = sys::stream_writev(fs, at_end.as_ptr(), 32);
    ensure_eq!(
        st(r),
        Some(S::InvalidArgs),
        "a write at the end with no room"
    );
    ensure_eq!(
        vmo_info(f)?.content_size,
        4096,
        "the content size is the VMO's size"
    );
    Ok(())
}

static APP_STREAM: AtomicU64 = AtomicU64::new(0);
static APP_BUF: AtomicU64 = AtomicU64::new(0);
static APP_TOTAL: AtomicU64 = AtomicU64::new(0);
static APP_ERR: AtomicU32 = AtomicU32::new(0);

/// Append 128 KiB, sixteen times: the counts that came back are summed (a call ended by an interrupt is short, or answers INTERRUPTED having written nothing).
extern "C" fn appends_big(_: usize) -> ! {
    let s = APP_STREAM.load(Ordering::SeqCst);
    let buf = APP_BUF.load(Ordering::SeqCst);
    for _ in 0..16 {
        let iov = [buf, 128 * 1024u64];
        let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
        let r = sys::stream_writev(s, args.as_ptr(), 32);
        match st(r) {
            Some(S::Ok) => {
                APP_TOTAL.fetch_add(r.a1 as u64, Ordering::SeqCst);
            }
            Some(S::Interrupted) => {}
            _ => APP_ERR.store(1, Ordering::SeqCst),
        }
    }
    sys::thread_exit(0)
}

/// Appenders that are interrupted while they wait for the append hold, or are in the middle of a call, let the next one in: the file holds exactly the bytes the calls reported, and an
/// append made afterwards is whole.
pub fn a_killed_appender_lets_the_next_one_in() -> Outcome {
    let v = file(1, true, 0)?;
    let buf = buf_map(128 * 1024, 0x42)?;
    APP_BUF.store(buf as u64, Ordering::SeqCst);
    APP_TOTAL.store(0, Ordering::SeqCst);
    APP_ERR.store(0, Ordering::SeqCst);
    let mut ts = [0u64; 3];
    for t in ts.iter_mut() {
        // (one stream each: the hold they queue for is the file's)
        APP_STREAM.store(stream(v, ast::WRITE | ast::APPEND)?, Ordering::SeqCst);
        *t = new_thread(appends_big, 0)?;
        nap(2)?;
    }
    for _ in 0..40 {
        for &t in &ts {
            sys::thread_interrupt(t);
        }
        nap(1)?;
    }
    for &t in &ts {
        wait_signal(t, sig::TERMINATED, 60_000, "an appender ended")?;
        sys::handle_close(t);
    }
    ensure_eq!(
        APP_ERR.load(Ordering::SeqCst),
        0,
        "an append answered a status that is neither OK nor INTERRUPTED"
    );
    let s = stream(v, ast::WRITE | ast::APPEND)?;
    let before = end_of(s)?;
    ensure_eq!(
        before,
        APP_TOTAL.load(Ordering::SeqCst),
        "the file holds the bytes the calls reported"
    );
    let iov = [buf as u64, 4096u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
    let r = sys::stream_writev(s, args.as_ptr(), 32);
    ensure_eq!(
        (r.status, r.a1),
        (0, 4096),
        "an append after the others were interrupted"
    );
    ensure_eq!(end_of(s)?, before + 4096, "it landed at the end");
    Ok(())
}

static PW_DONE: AtomicU32 = AtomicU32::new(0);

/// Eight appends of 1 MiB.
extern "C" fn appends_mebibytes(_: usize) -> ! {
    let s = APP_STREAM.load(Ordering::SeqCst);
    let buf = APP_BUF.load(Ordering::SeqCst);
    for _ in 0..8 {
        let iov = [buf, 1 << 20u64];
        let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
        let r = sys::stream_writev(s, args.as_ptr(), 32);
        if r.status != 0 || r.a1 != 1 << 20 {
            APP_ERR.store(1, Ordering::SeqCst);
        }
    }
    PW_DONE.store(1, Ordering::SeqCst);
    sys::thread_exit(0)
}

/// A write at an offset past the end takes the append hold, so it cannot land between the chunks of an append that is in flight: every run of the appended byte in the file is a whole
/// number of the 1 MiB appends.
pub fn a_pwrite_past_the_end_does_not_split_an_append() -> Outcome {
    let v = file(1, true, 0)?;
    APP_BUF.store(buf_map(1 << 20, b'A')? as u64, Ordering::SeqCst);
    APP_ERR.store(0, Ordering::SeqCst);
    PW_DONE.store(0, Ordering::SeqCst);
    let a = stream(v, ast::WRITE | ast::APPEND)?;
    APP_STREAM.store(a, Ordering::SeqCst);
    let t = new_thread(appends_mebibytes, 0)?;
    // (the first chunk of the first append is in: the append holds the hold)
    let r = stream(v, ast::READ | ast::WRITE)?;
    let until = sys::clock_get() + 30_000;
    while end_of(r)? == 0 && sys::clock_get() < until {
        sys::thread_yield();
    }
    let e = buf_map(4096, b'E')?;
    let iov = [e as u64, 4096u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 16 << 20];
    let w = sys::stream_writev(r, args.as_ptr(), 32);
    ensure_eq!((w.status, w.a1), (0, 4096), "the write past the end");
    wait_signal(t, sig::TERMINATED, 60_000, "the appender ended")?;
    sys::handle_close(t);
    ensure_eq!(APP_ERR.load(Ordering::SeqCst), 0, "an append failed");
    // scan the file: runs of 'A'
    let end = end_of(r)? as usize;
    let piece = buf_map(1 << 20, 0)?;
    let (mut run, mut total, mut at) = (0usize, 0usize, 0usize);
    let mut runs = Vec::new();
    while at < end {
        let n = (end - at).min(1 << 20);
        let x = sys::stream_xfer(r, false, piece, n, at as u64);
        ensure_eq!((x.status, x.a1 as usize), (0, n), "read the file");
        // SAFETY: `piece` is a mapped buffer of 1 MiB, and `n` bytes of it were just written by the kernel.
        let bytes = unsafe { core::slice::from_raw_parts(piece, n) };
        for &b in bytes {
            if b == b'A' {
                run += 1;
                total += 1;
            } else if run != 0 {
                runs.push(run);
                run = 0;
            }
        }
        at += n;
    }
    if run != 0 {
        runs.push(run);
    }
    ensure_eq!(total, 8 << 20, "the appended bytes in the file");
    ensure!(
        runs.iter().all(|r| r % (1 << 20) == 0),
        "an append was split by the write past the end: runs {runs:?}"
    );
    Ok(())
}

static SRC_ADDR: AtomicU64 = AtomicU64::new(0);
static SRC_STATUS: AtomicU32 = AtomicU32::new(u32::MAX);

/// A write whose only buffer is a page of a pager that never supplies it: it waits for the page, in the first chunk, holding nothing.
extern "C" fn writes_from_a_stalled_pager(_: usize) -> ! {
    let s = APP_STREAM.load(Ordering::SeqCst);
    let iov = [SRC_ADDR.load(Ordering::SeqCst), 100u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
    let r = sys::stream_writev(s, args.as_ptr(), 32);
    SRC_STATUS.store(r.status as u32, Ordering::SeqCst);
    sys::thread_exit(0)
}

/// An appender whose source page a pager never supplies stops nobody: in a later chunk it ends the call with what it has written (no wait with the hold held), and in the first chunk it
/// waits holding nothing, so another append goes through meanwhile; the pager's death ends that wait.
pub fn an_appender_whose_source_page_never_comes_stops_nobody() -> Outcome {
    let pg = ok(sys::pager_create(), "pager_create")?;
    let (pager, chan) = (pg.a1 as u64, pg.a2 as u64);
    let pvm = ok(sys::pager_create_vmo(pager, 7, 4096, 0), "a pager's VMO")?.a1 as u64;
    let at = ok(
        sys::process_map_anywhere(me()?, pvm, 0, 4096, PF_R | MW),
        "map it",
    )?
    .a1 as u64;
    let v = file(1, true, 0)?;
    let s = stream(v, ast::WRITE | ast::APPEND)?;
    // a later chunk: 64 KiB of good bytes, then the stalled page
    let good = buf_map(64 * 1024, b'g')?;
    let iov = [good as u64, 64 * 1024u64, at, 4096u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 2, 0];
    let r = sys::stream_writev(s, args.as_ptr(), 32);
    ensure_eq!(
        (r.status, r.a1),
        (0, 64 * 1024),
        "the call ends short at the page that never comes"
    );
    ensure_eq!(end_of(s)?, 64 * 1024, "and the file holds what was written");
    // the first chunk: the page is waited for with nothing held
    SRC_ADDR.store(at, Ordering::SeqCst);
    SRC_STATUS.store(u32::MAX, Ordering::SeqCst);
    let s2 = stream(v, ast::WRITE | ast::APPEND)?;
    APP_STREAM.store(s2, Ordering::SeqCst);
    let t = new_thread(writes_from_a_stalled_pager, 0)?;
    nap(20)?;
    ensure_eq!(
        SRC_STATUS.load(Ordering::SeqCst),
        u32::MAX,
        "the writer waits for the page"
    );
    let iov = [good as u64, 4096u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
    let r = sys::stream_writev(s, args.as_ptr(), 32);
    ensure_eq!(
        (r.status, r.a1),
        (0, 4096),
        "an append while another writer waits for its source page"
    );
    sys::handle_close(chan);
    sys::handle_close(pager);
    wait_signal(
        t,
        sig::TERMINATED,
        20_000,
        "the waiting writer ended with the pager",
    )?;
    sys::handle_close(t);
    ensure!(
        SRC_STATUS.load(Ordering::SeqCst) != 0,
        "the writer's call answered a status"
    );
    ensure_eq!(
        end_of(s)?,
        64 * 1024 + 4096,
        "nothing the stalled writer did is in the file"
    );
    Ok(())
}

static PRIO_DONE: AtomicU32 = AtomicU32::new(0);

/// The holder: priority 5, one append of 24 MiB (one call with twenty-four iovec entries, each the same 1 MiB buffer: long enough to be seen at one hart).
extern "C" fn low_holder(_: usize) -> ! {
    let _ = sys::thread_set_sched(0, 5, 0);
    let s = APP_STREAM.load(Ordering::SeqCst);
    let buf = APP_BUF.load(Ordering::SeqCst);
    let mut iov = [0u64; 48];
    for i in 0..24 {
        iov[2 * i] = buf;
        iov[2 * i + 1] = 1 << 20;
    }
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 24, 0];
    let r = sys::stream_writev(s, args.as_ptr(), 32);
    if r.status != 0 || r.a1 != 24 << 20 {
        APP_ERR.store(1, Ordering::SeqCst);
    }
    PRIO_DONE.store(1, Ordering::SeqCst);
    sys::thread_exit(0)
}

static WAITER_PRIO: AtomicU32 = AtomicU32::new(0);
static WAITER_STREAM: AtomicU64 = AtomicU64::new(0);

/// A waiter for the append hold, at the priority in `WAITER_PRIO`: one byte appended.
extern "C" fn waiter(_: usize) -> ! {
    let _ = sys::thread_set_sched(0, WAITER_PRIO.load(Ordering::SeqCst) as u8, 0);
    let s = WAITER_STREAM.load(Ordering::SeqCst);
    let b = [1u8];
    let iov = [b.as_ptr() as u64, 1u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
    let r = sys::stream_writev(s, args.as_ptr(), 32);
    if r.status != 0 {
        APP_ERR.store(1, Ordering::SeqCst);
    }
    sys::thread_exit(0)
}

/// A holder at priority 5 runs at the priority of the best of three waiters (10, 15 and 40, the best the third to come): the lend goes through the first waiter's one edge at the best
/// priority waiting, and the holder is seen at 40 while the others wait.
pub fn a_low_holder_runs_at_the_third_waiters_priority() -> Outcome {
    // (above every waiter, so that at one hart the sampling goes on while the holder runs)
    let _ = sys::thread_set_sched(0, 60, 0);
    let v = file(1, true, 0)?;
    APP_BUF.store(buf_map(1 << 20, b'L')? as u64, Ordering::SeqCst);
    APP_ERR.store(0, Ordering::SeqCst);
    PRIO_DONE.store(0, Ordering::SeqCst);
    APP_STREAM.store(stream(v, ast::WRITE | ast::APPEND)?, Ordering::SeqCst);
    let holder = new_thread(low_holder, 0)?;
    let probe = stream(v, ast::READ)?;
    let until = sys::clock_get() + 30_000;
    while end_of(probe)? == 0 && PRIO_DONE.load(Ordering::SeqCst) == 0 && sys::clock_get() < until {
        sys::thread_yield();
    }
    let mut ts = Vec::new();
    for p in [10u32, 15, 40] {
        WAITER_PRIO.store(p, Ordering::SeqCst);
        WAITER_STREAM.store(stream(v, ast::WRITE | ast::APPEND)?, Ordering::SeqCst);
        ts.push(new_thread(waiter, 0)?);
        nap(5)?;
    }
    let mut peak = 0u64;
    let deadline = sys::clock_get() + 20_000;
    while PRIO_DONE.load(Ordering::SeqCst) == 0 && sys::clock_get() < deadline && peak < 40 {
        let mut buf = [0u8; rt::abi::info::ThreadInfo::BYTES];
        if sys::object_get_info(holder, rt::abi::info::THREAD, &mut buf).status == 0 {
            peak = peak.max(rt::abi::info::ThreadInfo::from_bytes(&buf).effective_priority);
        }
        nap(1)?;
    }
    wait_signal(holder, sig::TERMINATED, 60_000, "the holder ended")?;
    for t in ts {
        wait_signal(t, sig::TERMINATED, 60_000, "a waiter ended")?;
        sys::handle_close(t);
    }
    let _ = sys::thread_set_sched(0, 10, 0);
    ensure_eq!(APP_ERR.load(Ordering::SeqCst), 0, "a call failed");
    ensure!(
        peak >= 40,
        "the holder, at 5, was seen at {peak}: the best waiter's priority is 40"
    );
    Ok(())
}

/// A waiter that appends one byte through the stream `WAITER_STREAM` **at its seek offset** (`AT_SEEK`: it takes the stream's seek hold, then the file's append hold), at the priority
/// in `WAITER_PRIO`.
extern "C" fn seek_waiter(_: usize) -> ! {
    let _ = sys::thread_set_sched(0, WAITER_PRIO.load(Ordering::SeqCst) as u8, 0);
    let s = WAITER_STREAM.load(Ordering::SeqCst);
    let b = [1u8];
    let iov = [b.as_ptr() as u64, 1u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, AT];
    let r = sys::stream_writev(s, args.as_ptr(), 32);
    // (a caller whose wait was interrupted answers INTERRUPTED: the donation test ends X's wait so)
    if r.status != 0 && st(r) != Some(S::Interrupted) {
        APP_ERR.store(1, Ordering::SeqCst);
    }
    sys::thread_exit(0)
}

/// The holder's effective priority, as `object_get_info` THREAD says.
fn effective_of(t: u64) -> Result<u64, Detail> {
    let mut buf = [0u8; rt::abi::info::ThreadInfo::BYTES];
    ok(
        sys::object_get_info(t, rt::abi::info::THREAD, &mut buf),
        "object_get_info THREAD",
    )?;
    Ok(rt::abi::info::ThreadInfo::from_bytes(&buf).effective_priority)
}

/// A thread that has run and is blocked now: its CPU time is more than 0 and does not move over two naps in a row (the caller is above it, so at one hart it would run during a nap if it
/// could). The proof that a waiter has queued, which the tests that follow need before they raise it.
fn blocked(t: u64) -> Outcome {
    let cpu = |t: u64| -> Result<u64, Detail> {
        let mut buf = [0u8; rt::abi::info::ThreadInfo::BYTES];
        ok(
            sys::object_get_info(t, rt::abi::info::THREAD, &mut buf),
            "object_get_info THREAD",
        )?;
        Ok(rt::abi::info::ThreadInfo::from_bytes(&buf).cpu_ns)
    };
    let until = sys::clock_get() + 20_000;
    let mut last = 0;
    let mut same = 0;
    while sys::clock_get() < until {
        nap(5)?;
        let now = cpu(t)?;
        same = if now != 0 && now == last { same + 1 } else { 0 };
        if same >= 2 {
            return Ok(());
        }
        last = now;
    }
    Err(detail("a waiter did not block"))
}

/// The shape of both STR14 tests (D23): a holder H (5) appends 24 MiB; F (5) queues for the append hold; W (5) takes the seek hold of stream `s` with an `AT_SEEK` append and queues second
/// for the append hold. Returns the handles (H, F, W) and the stream `s`; the caller's priority is above every one of them, so that at one hart they run only while it naps.
fn behind_the_first() -> Result<(u64, u64, u64, u64), Detail> {
    // (above every waiter, so that at one hart the sampling goes on while the holder runs)
    let _ = sys::thread_set_sched(0, 60, 0);
    let v = file(1, true, 0)?;
    APP_BUF.store(buf_map(1 << 20, b'L')? as u64, Ordering::SeqCst);
    APP_ERR.store(0, Ordering::SeqCst);
    PRIO_DONE.store(0, Ordering::SeqCst);
    APP_STREAM.store(stream(v, ast::WRITE | ast::APPEND)?, Ordering::SeqCst);
    let h = new_thread(low_holder, 0)?;
    let probe = stream(v, ast::READ)?;
    let until = sys::clock_get() + 30_000;
    while end_of(probe)? == 0 && PRIO_DONE.load(Ordering::SeqCst) == 0 && sys::clock_get() < until {
        sys::thread_yield();
    }
    WAITER_PRIO.store(5, Ordering::SeqCst);
    WAITER_STREAM.store(stream(v, ast::WRITE | ast::APPEND)?, Ordering::SeqCst);
    let f = new_thread(waiter, 0)?;
    blocked(f)?;
    let s = stream(v, ast::WRITE | ast::APPEND)?;
    WAITER_STREAM.store(s, Ordering::SeqCst);
    let w = new_thread(seek_waiter, 0)?;
    // (W is queued behind F for the append hold, and has the stream's seek hold: it is asleep before anything below raises it)
    blocked(w)?;
    ensure_eq!(
        PRIO_DONE.load(Ordering::SeqCst),
        0,
        "the holder is still appending"
    );
    ensure_eq!(effective_of(h)?, 5, "nobody lends to the holder yet");
    Ok((h, f, w, s))
}

/// The end of the STR14 tests: everything finishes, and the caller's priority goes back.
fn behind_the_first_end(ts: &[u64]) -> Outcome {
    for &t in ts {
        wait_signal(t, sig::TERMINATED, 60_000, "a thread ended")?;
        sys::handle_close(t);
    }
    let _ = sys::thread_set_sched(0, 10, 0);
    ensure_eq!(APP_ERR.load(Ordering::SeqCst), 0, "a call failed");
    Ok(())
}

/// D23 rule B (STR14): a donation to a waiter that is not first reaches the holder. H (5) appends; F (5) queues; W (5) holds the stream `s`'s seek hold and queues second; X (40) calls on
/// `s`, queues on the seek hold and lends to W. X -> S -> W -> A -> H: the holder is seen at 40, though W queued at 5 behind F, and is back at 5 when X goes.
pub fn a_waiter_behind_the_first_raised_by_a_donation_raises_the_holder() -> Outcome {
    let (h, f, w, s) = behind_the_first()?;
    WAITER_PRIO.store(40, Ordering::SeqCst);
    WAITER_STREAM.store(s, Ordering::SeqCst);
    let x = new_thread(seek_waiter, 0)?;
    // (X runs at once, above H: its call queues on the seek hold W has)
    blocked(x)?;
    let seen = effective_of(h)?;
    let w_seen = effective_of(w)?;
    // X's wait is ended (an interrupt): the lend goes back at once, and the holder is at 5 again with W still queued
    sys::thread_interrupt(x);
    wait_signal(x, sig::TERMINATED, 60_000, "X ended")?;
    let h_after = effective_of(h)?;
    let w_after = effective_of(w)?;
    behind_the_first_end(&[h, f, w, x])?;
    ensure_eq!(w_seen, 40, "W is lent X's priority");
    ensure_eq!(
        seen,
        40,
        "the holder, at 5, with W second in line for the append hold, is lent what W is lent"
    );
    ensure_eq!(w_after, 5, "W is back at 5 when X's wait ended");
    ensure_eq!(h_after, 5, "the holder is back at 5 when X's wait ended");
    Ok(())
}

/// D23 rule B (STR14): `thread_set_sched` of a waiter that is not first reaches the holder, and so does a lowering of it. As above, with no X: W is set to 40 and the holder is seen at 40;
/// W is set to 5 again before its turn, and the holder is back at 5.
pub fn a_waiter_behind_the_first_raised_by_thread_set_sched_raises_the_holder() -> Outcome {
    let (h, f, w, _s) = behind_the_first()?;
    ensure_eq!(
        st(sys::thread_set_sched(w, 40, 0)),
        Some(S::Ok),
        "thread_set_sched of W"
    );
    let raised = effective_of(h)?;
    ensure_eq!(
        st(sys::thread_set_sched(w, 5, 0)),
        Some(S::Ok),
        "thread_set_sched of W, back"
    );
    let lowered = effective_of(h)?;
    behind_the_first_end(&[h, f, w])?;
    ensure_eq!(
        raised,
        40,
        "the holder, at 5, with W second in line, is seen at the priority W was set to"
    );
    ensure_eq!(lowered, 5, "and back at 5 when W is set to 5 again");
    Ok(())
}

/// STR14: every file and every stream has one hold node in the donation graph, made with its record and retired after the record goes: the kernel's count of live nodes
/// (`debug_stat` 413) is what it was before after files and streams were made and closed, by the paths that make a node (`stream_create`, `file_create`, `pager_create_vmo`) and the ones that
/// refuse (a WRITE stream over a private copy of a RESERVE VMO, a second size). A node a path forgot to retire is a number that stays up.
pub fn hold_nodes_are_made_and_retired_with_their_records() -> Outcome {
    let live = || sys::debug_stat(413);
    let mut open = Vec::new();
    let pg = ok(sys::pager_create(), "pager_create")?;
    // (STR22: a pager's VMO is a file and takes a WRITE stream; memory that does not is a LARGE VMO)
    let base0 = live();
    let reserve = vmo(1)?;
    let refused = ok(
        sys::vmo_create_flags(512, 0, rt::abi::vmo_flags::LARGE),
        "a LARGE VMO",
    )?
    .a1 as u64;
    let base = live();
    for _ in 0..6 {
        let v = file(1, true, 0)?;
        let s = stream(v, ast::WRITE | ast::APPEND)?;
        let s2 = stream(v, ast::READ)?;
        open.push(v);
        open.push(s);
        open.push(s2);
        // (a pager's VMO: a file, with its maker's record and node)
        open.push(
            ok(
                sys::pager_create_vmo(pg.a1 as u64, 1, 4096, 0),
                "a pager's VMO",
            )?
            .a1 as u64,
        );
        // (refused: a WRITE stream over a LARGE VMO (STR18: the gate), and the nodes made for it are given back at once)
        ensure!(
            sys::stream_create(refused, ast::WRITE, 0, 0).status != 0,
            "a WRITE stream over a LARGE VMO is refused"
        );
        // (refused: a content size is set once as a first size; a second is a change, which makes no record)
        ok(sys::vmo_set_content_size(v, 10), "a second content size")?;
    }
    // (6 files, 12 streams, 6 pager's files: 24 nodes, each made with its record)
    ensure_eq!(
        live(),
        base + 24,
        "a node for each file and each stream, none for the refused"
    );
    for h in open {
        sys::handle_close(h);
    }
    sys::handle_close(refused);
    sys::handle_close(reserve);
    // (the records go with their objects, by the kernel's deferred work: the nodes follow)
    let until = sys::clock_get() + 30_000;
    // (at most what there was before: the nodes of an earlier test's objects may be retired meanwhile)
    while live() > base0 && sys::clock_get() < until {
        nap(5)?;
    }
    ensure!(
        live() <= base0,
        "every hold node was retired after its record went: {} live, {} before",
        live(),
        base0
    );
    sys::handle_close(pg.a1 as u64);
    sys::handle_close(pg.a2 as u64);
    Ok(())
}

/// A stream write is a `vmo_write` for the code-creation policy (T384): a program whose job has `MAKE_EXEC` denied after it started has its `stream_writev` into a VMO an executable
/// mapping of its space sees refused, nothing written; with no executable mapping the write is made, and the VMO is not mapped executable in the job afterwards.
pub fn a_stream_write_obeys_the_code_creation_policy() -> Outcome {
    use rt::abi::deny as d;
    let root = root_job()?;
    let j = job(root, u64::MAX, u64::MAX, u64::MAX)?;
    let (p, mine) = launch_image_in(IMAGE.load(Ordering::Relaxed), 87, j)?;
    child_ready(p, mine)?;
    let l = rt::sys::JobLimits::new(rt::sys::NO_LIMITS).with_deny(d::MAKE_EXEC);
    ensure_eq!(
        st(rt::sys::job_set_limits_with(j, &l)),
        Some(S::Ok),
        "the bit is added to the running child's job"
    );
    let (denied, fine) = (S::AccessDenied.code(), S::Ok.code());
    let v = file(4, false, 4 * 4096)?;
    let s = stream(v, ast::WRITE | ast::READ)?;
    let theirs = ok(sys::handle_duplicate(s, Rights::SAME.0), "duplicate")?.a1 as u64;
    let x = ok(
        sys::process_map_anywhere(p, v, 0, 0x4000, PF_R | PF_X),
        "map X in the child",
    )?
    .a1 as u64;
    // (the child's first message carries the stream, and its byte `s` says to write it with `stream_writev`)
    let hs = [theirs];
    ensure_eq!(
        sys::channel_write(mine, b"s".as_ptr(), 1, hs.as_ptr(), 1).status,
        0,
        "send the stream"
    );
    ensure_eq!(
        policy_child_answer(mine, "the child's stream_writev")?,
        denied,
        "stream_writev into a VMO an executable mapping of the job sees"
    );
    let mut got = [0xffu8; 1];
    ok(sys::vmo_read(v, 0, got.as_mut_ptr(), 1), "vmo_read")?;
    ensure_eq!(got[0], 0, "nothing was written");
    ok(sys::process_unmap(p, x), "unmap X")?;
    ensure_eq!(
        sys::channel_write(mine, b"s".as_ptr(), 1, core::ptr::null(), 0).status,
        0,
        "ask again"
    );
    ensure_eq!(
        policy_child_answer(mine, "the child's second stream_writev")?,
        fine,
        "the write with no executable mapping"
    );
    ensure_eq!(
        st(sys::process_map_anywhere(p, v, 0, 0x4000, PF_R | PF_X)),
        Some(S::AccessDenied),
        "a VMO written through a stream by the job is not mapped executable in it"
    );
    end_policy_child(p)?;
    sys::handle_close(mine);
    sys::handle_close(p);
    sys::handle_close(j);
    Ok(())
}

// ---- STR2: grants. A write past the limit a pager allows asks the pager (one GRANT request) and sleeps until it grants a range or fails it.

const GRANT_KEY: u64 = 0x77;
const GR_PAGE: u64 = 4096;

static GR_STREAM: AtomicU64 = AtomicU64::new(0);
static GR_BUF: AtomicU64 = AtomicU64::new(0);
static GR_LEN: AtomicU64 = AtomicU64::new(0);
static GR_DONE: AtomicU32 = AtomicU32::new(0);
static GR_STATUS: AtomicU64 = AtomicU64::new(0);
static GR_COUNT: AtomicU64 = AtomicU64::new(0);

/// One `stream_writev` of `GR_LEN` bytes from `GR_BUF` to `GR_STREAM`; its status and count are left in `GR_STATUS` and `GR_COUNT`.
extern "C" fn grant_writer(_: usize) -> ! {
    let s = GR_STREAM.load(Ordering::SeqCst);
    let iov = [GR_BUF.load(Ordering::SeqCst), GR_LEN.load(Ordering::SeqCst)];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
    let r = sys::stream_writev(s, args.as_ptr(), 32);
    GR_STATUS.store(r.status as i64 as u64, Ordering::SeqCst);
    GR_COUNT.store(r.a1 as u64, Ordering::SeqCst);
    GR_DONE.store(1, Ordering::SeqCst);
    sys::thread_exit(0)
}

/// A file of 16 pages with content size `content` and a pager that allows its growth: (pager, request channel, VMO, an APPEND stream). The writer's buffer is `bytes` bytes.
fn granted(content: u64, bytes: u64) -> Result<(u64, u64, u64, u64), Detail> {
    let v = file(16, true, content)?;
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    ok(
        sys::pager_attach_grants(pager, v, GRANT_KEY),
        "pager_attach_grants",
    )?;
    // (STR20: the writer is a client's: a stream made from a File meets the limit; one made from the VMO handle is the server's own and raises it)
    let f = view(v)?;
    let s = stream(f, ast::WRITE | ast::APPEND)?;
    sys::handle_close(f);
    GR_STREAM.store(s, Ordering::SeqCst);
    GR_BUF.store(buf_map(bytes, 0x5a)? as u64, Ordering::SeqCst);
    GR_LEN.store(bytes, Ordering::SeqCst);
    GR_DONE.store(0, Ordering::SeqCst);
    GR_STATUS.store(0, Ordering::SeqCst);
    GR_COUNT.store(0, Ordering::SeqCst);
    Ok((pager, ch, v, s))
}

/// Is a request waiting on `ch` after `ticks`?
fn request_waiting(ch: u64, ticks: u64) -> bool {
    sys::object_wait(ch, sig::READABLE, sys::clock_get() + ticks).status == 0
}

/// A three-page append with a limit of 0: the writer asks once for the whole write, sleeps, and a grant of one page makes it ask for the rest only; when that is granted it writes.
pub fn a_write_past_the_grant_waits_for_the_server() -> Outcome {
    let (pager, ch, v, s) = granted(0, 3 * GR_PAGE)?;
    let t = new_thread(grant_writer, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (GRANT_KEY, 0, 3 * GR_PAGE, rt::abi::pager::GRANT),
        "one GRANT request, for the whole write"
    );
    ensure!(!request_waiting(ch, 20), "no second request while it waits");
    ensure_eq!(GR_DONE.load(Ordering::SeqCst), 0, "the writer waits");
    ensure_eq!(end_of(s)?, 0, "nothing is written while it waits");
    let r = ok(sys::pager_grant(pager, v, 0, GR_PAGE), "grant a page")?;
    ensure_eq!(r.a1 as u64, GR_PAGE, "the limit");
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (GRANT_KEY, GR_PAGE, 2 * GR_PAGE, rt::abi::pager::GRANT),
        "the rest only"
    );
    ensure_eq!(GR_DONE.load(Ordering::SeqCst), 0, "still waiting");
    ensure_eq!(
        st(sys::pager_grant(pager, v, 2 * GR_PAGE, GR_PAGE)),
        Some(S::BadState),
        "a grant that leaves a gap"
    );
    ok(
        sys::pager_grant(pager, v, GR_PAGE, 2 * GR_PAGE),
        "grant the rest",
    )?;
    wait_signal(t, sig::TERMINATED, 2000, "the writer ends")?;
    sys::handle_close(t);
    ensure_eq!(
        (
            GR_STATUS.load(Ordering::SeqCst),
            GR_COUNT.load(Ordering::SeqCst)
        ),
        (0, 3 * GR_PAGE),
        "the whole write"
    );
    ensure_eq!(end_of(s)?, 3 * GR_PAGE, "the file's size");
    let rs = stream(v, ast::READ)?;
    let got = read_all(rs, 3 * GR_PAGE as usize)?;
    ensure!(
        got.len() == 3 * GR_PAGE as usize && got.iter().all(|&b| b == 0x5a),
        "its bytes"
    );
    for h in [rs, s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A refused range ends the write: with nothing moved, the status the server gave; the next write, inside what was granted, goes through.
pub fn a_failed_grant_ends_the_write_short() -> Outcome {
    let (pager, ch, v, s) = granted(0, 3 * GR_PAGE)?;
    ok(sys::pager_grant(pager, v, 0, GR_PAGE), "grant a page")?;
    let t = new_thread(grant_writer, 0)?;
    let (_, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (off, len, kind),
        (GR_PAGE, 2 * GR_PAGE, rt::abi::pager::GRANT),
        "the request"
    );
    ensure_eq!(
        st(sys::pager_fail(
            pager,
            v,
            GR_PAGE,
            2 * GR_PAGE,
            S::Quota as i32
        )),
        Some(S::InvalidArgs),
        "pager_fail is for the pages of a pager's VMO: it touches no grant wait"
    );
    ensure_eq!(GR_DONE.load(Ordering::SeqCst), 0, "still waiting");
    ensure_eq!(
        st(sys::pager_fail_grant(
            0xdead_beef,
            v,
            GR_PAGE,
            GR_PAGE,
            S::Quota as i32
        )),
        Some(S::BadHandle),
        "a stale pager handle"
    );
    ensure_eq!(
        st(sys::pager_fail_grant(
            v,
            v,
            GR_PAGE,
            GR_PAGE,
            S::Quota as i32
        )),
        Some(S::WrongType),
        "a VMO is no pager"
    );
    let other = ok(sys::pager_create(), "a second pager")?;
    ensure_eq!(
        st(sys::pager_fail_grant(
            other.a1 as u64,
            v,
            GR_PAGE,
            GR_PAGE,
            S::Quota as i32
        )),
        Some(S::AccessDenied),
        "another pager's file"
    );
    sys::handle_close(other.a1 as u64);
    sys::handle_close(other.a2 as u64);
    ensure_eq!(
        st(sys::pager_fail_grant(pager, v, GR_PAGE, GR_PAGE, 0)),
        Some(S::InvalidArgs),
        "OK is no failure"
    );
    ensure_eq!(
        st(sys::pager_fail_grant(
            pager,
            v,
            GR_PAGE,
            2 * GR_PAGE,
            S::Quota as i32
        )),
        Some(S::Ok),
        "fail the grant"
    );
    wait_signal(t, sig::TERMINATED, 2000, "the writer ends")?;
    sys::handle_close(t);
    // (the write takes the bytes the limit holds, one page, and ends OK short)
    ensure_eq!(
        (
            GR_STATUS.load(Ordering::SeqCst),
            GR_COUNT.load(Ordering::SeqCst)
        ),
        (0, GR_PAGE),
        "the bytes under the limit, OK, short"
    );
    let count = GR_COUNT.load(Ordering::SeqCst);
    let size = end_of(s)?;
    ensure_eq!(size, count, "the file holds what the call reported");
    ok(sys::pager_revoke(pager, v, 0, 16 * GR_PAGE), "revoke")?;
    for h in [s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// The server's death ends the waiting write with PEER_CLOSED, and nothing was written.
pub fn a_server_that_dies_fails_the_waiting_write() -> Outcome {
    let (pager, ch, v, s) = granted(0, 2 * GR_PAGE)?;
    let t = new_thread(grant_writer, 0)?;
    pager_request(ch)?;
    ensure_eq!(GR_DONE.load(Ordering::SeqCst), 0, "the writer waits");
    sys::handle_close(pager);
    wait_signal(t, sig::TERMINATED, 2000, "the death ends the wait")?;
    sys::handle_close(t);
    ensure_eq!(
        GR_STATUS.load(Ordering::SeqCst) as i64,
        S::PeerClosed as i64,
        "PEER_CLOSED"
    );
    ensure_eq!(end_of(s)?, 0, "nothing was written");
    for h in [s, v, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// An interrupt ends the wait INTERRUPTED with nothing moved, and the append hold the writer kept is free: a write inside a grant goes through.
pub fn an_interrupt_ends_a_wait_for_a_grant() -> Outcome {
    let (pager, ch, v, s) = granted(0, 2 * GR_PAGE)?;
    let t = new_thread(grant_writer, 0)?;
    pager_request(ch)?;
    ensure_eq!(GR_DONE.load(Ordering::SeqCst), 0, "the writer waits");
    sys::thread_interrupt(t);
    wait_signal(t, sig::TERMINATED, 2000, "the interrupt ends the wait")?;
    sys::handle_close(t);
    ensure_eq!(
        GR_STATUS.load(Ordering::SeqCst) as i64,
        S::Interrupted as i64,
        "INTERRUPTED"
    );
    ensure_eq!(end_of(s)?, 0, "no byte was written");
    ok(sys::pager_grant(pager, v, 0, GR_PAGE), "grant a page")?;
    let buf = GR_BUF.load(Ordering::SeqCst);
    let iov = [buf, 100u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
    let r = sys::stream_writev(s, args.as_ptr(), 32);
    ensure_eq!((r.status, r.a1), (0, 100), "the append hold is free");
    for h in [s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A revoke lowers the limit and never below the content; a grant that would leave a gap above what is left is refused; a revoke ends no wait. STR18 (item 10): both calls answer the bytes they moved, the range of
/// a revoke must reach the limit (a limit has no hole), and the limit is read from the VMO topic.
pub fn a_revoke_then_a_grant_leaves_no_gap() -> Outcome {
    let (pager, ch, v, s) = granted(100, 100)?;
    let n = |r: Ret, what: &str| -> Result<u64, Detail> { Ok(ok(r, what)?.a1 as u64) };
    ensure_eq!(vmo_info(v)?.limit, GR_PAGE, "the limit after the attach");
    ensure_eq!(
        n(sys::pager_grant(pager, v, GR_PAGE, 7 * GR_PAGE), "grant")?,
        7 * GR_PAGE,
        "the bytes granted"
    );
    ensure_eq!(vmo_info(v)?.limit, 8 * GR_PAGE, "the limit after the grant");
    ensure_eq!(
        n(
            sys::pager_revoke(pager, v, 3 * GR_PAGE, 5 * GR_PAGE),
            "revoke"
        )?,
        5 * GR_PAGE,
        "the bytes taken back"
    );
    ensure_eq!(
        vmo_info(v)?.limit,
        3 * GR_PAGE,
        "the limit after the revoke"
    );
    ensure_eq!(
        st(sys::pager_revoke(pager, v, 0, GR_PAGE)),
        Some(S::InvalidArgs),
        "a range that stops short of the limit: a limit has no hole"
    );
    ensure_eq!(
        st(sys::pager_revoke(pager, v, GR_PAGE, 0)),
        Some(S::InvalidArgs),
        "no length"
    );
    ensure_eq!(
        n(sys::pager_revoke(pager, v, 0, 3 * GR_PAGE), "revoke to 0")?,
        2 * GR_PAGE,
        "never below the content, rounded up to a page"
    );
    ensure_eq!(
        vmo_info(v)?.limit,
        GR_PAGE,
        "the limit is the content's page"
    );
    ensure_eq!(
        n(
            sys::pager_revoke(pager, v, 9 * GR_PAGE, GR_PAGE),
            "revoke up"
        )?,
        0,
        "a revoke never raises"
    );
    ensure_eq!(vmo_info(v)?.limit, GR_PAGE, "the limit stays");
    ensure_eq!(
        st(sys::pager_grant(pager, v, 2 * GR_PAGE, GR_PAGE)),
        Some(S::BadState),
        "a gap"
    );
    ensure_eq!(
        n(
            sys::pager_grant(pager, v, GR_PAGE, GR_PAGE),
            "grant from the limit"
        )?,
        GR_PAGE,
        "the bytes granted"
    );
    ensure_eq!(vmo_info(v)?.limit, 2 * GR_PAGE, "the limit");
    ensure_eq!(
        st(sys::pager_grant(pager, v, 1, GR_PAGE)),
        Some(S::InvalidArgs),
        "an offset that is not a page's"
    );
    ensure_eq!(
        st(sys::pager_revoke(pager, v, 7, GR_PAGE)),
        Some(S::InvalidArgs),
        "an offset that is not a page's"
    );
    ensure_eq!(
        st(sys::pager_attach_grants(pager, v, 5)),
        Some(S::BadState),
        "a pager allows its growth already"
    );
    ensure_eq!(
        st(sys::pager_attach_grants(pager, 0xdead_beef, 5)),
        Some(S::BadHandle),
        "a stale handle"
    );
    ensure_eq!(
        st(sys::pager_grant(v, v, 0, GR_PAGE)),
        Some(S::WrongType),
        "a VMO is no pager"
    );
    let plain = vmo(1)?;
    ensure_eq!(
        st(sys::pager_grant(pager, plain, 0, GR_PAGE)),
        Some(S::InvalidArgs),
        "a VMO no pager allows the growth of"
    );
    let bare = ok(
        sys::vmo_create_flags(2, 0, rt::abi::vmo_flags::RESIZABLE),
        "a VMO made with vmo_create",
    )?
    .a1 as u64;
    ensure_eq!(
        st(sys::pager_attach_grants(pager, bare, 5)),
        Some(S::Ok),
        "STR18: every VMO has a content size: a plain one takes a granter"
    );
    let other = ok(sys::pager_create(), "a second pager")?;
    ensure_eq!(
        st(sys::pager_grant(other.a1 as u64, v, 0, GR_PAGE)),
        Some(S::AccessDenied),
        "another pager's file"
    );
    for h in [
        s,
        v,
        pager,
        ch,
        plain,
        bare,
        other.a1 as u64,
        other.a2 as u64,
    ] {
        sys::handle_close(h);
    }
    Ok(())
}

/// The server answers a GRANT request by growing the file itself (`vmo_set_content_size`, which raises the limit with it): the waiting writer goes on, with no `pager_grant`.
pub fn a_servers_own_growth_ends_a_wait_for_a_grant() -> Outcome {
    let (pager, ch, v, s) = granted(0, 100)?;
    let t = new_thread(grant_writer, 0)?;
    pager_request(ch)?;
    nap(5)?;
    ensure_eq!(GR_DONE.load(Ordering::SeqCst), 0, "the writer waits");
    ok(sys::vmo_set_content_size(v, 100), "the server's own growth")?;
    wait_signal(t, sig::TERMINATED, 2000, "the growth ends the wait")?;
    sys::handle_close(t);
    ensure_eq!(
        (
            GR_STATUS.load(Ordering::SeqCst),
            GR_COUNT.load(Ordering::SeqCst)
        ),
        (0, 100),
        "the write went on"
    );
    ensure_eq!(end_of(s)?, 200, "after the server's 100 bytes");
    for h in [s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A pager that allows a file's growth is never a swap area (`swap_attach` is BAD_STATE), and a swap area never allows one (`pager_attach_grants` is BAD_STATE).
pub fn a_grantor_is_never_a_swap_area() -> Outcome {
    let res = ok(rt::roots::resource(), "root resource")?.a1 as u64;
    let swap = ok(sys::resource_swap(res), "resource_swap")?.a1 as u64;
    let (pager, ch, v, s) = granted(0, GR_PAGE)?;
    let win = vmo(2)?;
    ok(sys::vmo_commit(win, 0, 8192), "commit the window")?;
    ensure_eq!(
        st(sys::swap_attach(swap, pager, win, 2, 4, 0)),
        Some(S::BadState),
        "a pager that allows a file's growth is no swap area"
    );
    let r = ok(sys::pager_create(), "pager_create")?;
    ok(sys::swap_attach(swap, r.a1 as u64, win, 2, 4, 0), "an area")?;
    let f = file(4, true, 0)?;
    ensure_eq!(
        st(sys::pager_attach_grants(r.a1 as u64, f, 1)),
        Some(S::BadState),
        "a swap area allows no file's growth"
    );
    // (the area goes with its channel)
    for h in [r.a2 as u64, s, v, pager, ch, win, f] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A thousand small appends inside one grant send no request; the one that goes past it sends exactly one, however long it then waits.
pub fn a_thousand_small_appends_inside_one_grant_send_one_request() -> Outcome {
    let (pager, ch, v, s) = granted(0, GR_PAGE)?;
    ok(sys::pager_grant(pager, v, 0, GR_PAGE), "grant a page")?;
    let buf = GR_BUF.load(Ordering::SeqCst);
    for i in 0..1000 {
        let iov = [buf, 1u64];
        let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
        let r = sys::stream_writev(s, args.as_ptr(), 32);
        ensure_eq!((r.status, r.a1), (0, 1), "append {i}");
    }
    ensure!(!request_waiting(ch, 20), "a thousand appends sent nothing");
    let t = new_thread(grant_writer, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (GRANT_KEY, GR_PAGE, GR_PAGE, rt::abi::pager::GRANT),
        "exactly the page the write needs"
    );
    ensure!(!request_waiting(ch, 20), "and no second request");
    ok(sys::pager_grant(pager, v, GR_PAGE, GR_PAGE), "grant it")?;
    wait_signal(t, sig::TERMINATED, 2000, "the writer ends")?;
    sys::handle_close(t);
    ensure_eq!(GR_COUNT.load(Ordering::SeqCst), GR_PAGE, "the write");
    ensure_eq!(end_of(s)?, 1000 + GR_PAGE, "the file");
    for h in [s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// QUOTA at the stream calls: a stream's record is charged to the job it names, and a resizable VMO's growth to the job the VMO was made in; each refusal changes nothing
/// (`stream_create`, `stream_writev` and `vmo_set_content_size`).
pub fn a_stream_refusal_for_quota_changes_nothing() -> Outcome {
    let root = root_job()?;
    // (a job with room for the VMO and its content size, measured in one without a limit, and not 16 bytes more)
    let scratch = job(root, u64::MAX, u64::MAX, 64)?;
    let probe = ok(
        sys::vmo_create_flags(1, scratch, rt::abi::vmo_flags::RESIZABLE),
        "a VMO in the scratch job",
    )?
    .a1 as u64;
    ok(sys::vmo_set_content_size(probe, 0), "its content size")?;
    let used = job_use(scratch, R::KernelBytes)?.0;
    let tight = job_kb(root, u64::MAX, u64::MAX, 64, used + 16)?;
    let v = ok(
        sys::vmo_create_flags(1, tight, rt::abi::vmo_flags::RESIZABLE),
        "a VMO in the tight job",
    )?
    .a1 as u64;
    ok(sys::vmo_set_content_size(v, 0), "its content size")?;
    ensure_eq!(
        st(sys::stream_create(v, ast::READ | ast::WRITE, 0, tight)),
        Some(S::Quota),
        "a stream the job cannot pay for"
    );
    // (a job with two pages: the VMO is one, and a growth to three is refused)
    let two = job_kb(root, u64::MAX, u64::MAX, 2, u64::MAX)?;
    let g = ok(
        sys::vmo_create_flags(1, two, rt::abi::vmo_flags::RESIZABLE),
        "a VMO in the two-page job",
    )?
    .a1 as u64;
    ok(sys::vmo_set_content_size(g, 10), "its content size")?;
    ensure_eq!(
        st(sys::vmo_set_content_size(g, 3 * 4096)),
        Some(S::Quota),
        "a growth the job cannot pay for"
    );
    let s = stream(g, ast::READ | ast::WRITE)?;
    let buf = buf_map(3 * 4096, 7)?;
    let iov = [buf as u64, 3 * 4096u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
    ensure_eq!(
        st(sys::stream_writev(s, args.as_ptr(), 32)),
        Some(S::Quota),
        "a write that must grow the VMO past its job's pages"
    );
    ensure_eq!(end_of(s)?, 10, "nothing was written");
    Ok(())
}

/// A read that waits for the stream's seek hold and is interrupted answers INTERRUPTED with nothing moved, and the hold goes on to the next reader.
pub fn a_read_waiting_for_the_seek_hold_is_interrupted() -> Outcome {
    // (inside the test, so that the suite's table of calls and statuses reads the reader with it)
    static RD_ERR: AtomicU32 = AtomicU32::new(0);
    static RD_INTR: AtomicU32 = AtomicU32::new(0);

    // Read 256 KiB from the stream's own offset, again and again from the start.
    extern "C" fn reads_big(_: usize) -> ! {
        let s = APP_STREAM.load(Ordering::SeqCst);
        let buf = APP_BUF.load(Ordering::SeqCst);
        for _ in 0..24 {
            sys::stream_seek(s, ast::SEEK_SET, 0);
            let iov = [buf, 256 * 1024u64];
            let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, AT];
            match st(sys::stream_readv(s, args.as_ptr(), 32)) {
                Some(S::Ok) => {}
                Some(S::Interrupted) => {
                    RD_INTR.fetch_add(1, Ordering::SeqCst);
                }
                _ => RD_ERR.store(1, Ordering::SeqCst),
            }
        }
        sys::thread_exit(0)
    }

    let v = file(64, false, 256 * 1024)?;
    APP_BUF.store(buf_map(256 * 1024, 0)? as u64, Ordering::SeqCst);
    APP_STREAM.store(stream(v, ast::READ)?, Ordering::SeqCst);
    RD_ERR.store(0, Ordering::SeqCst);
    RD_INTR.store(0, Ordering::SeqCst);
    let mut ts = [0u64; 3];
    for t in ts.iter_mut() {
        *t = new_thread(reads_big, 0)?;
    }
    for _ in 0..200 {
        for &t in &ts {
            sys::thread_interrupt(t);
        }
        nap(1)?;
    }
    for &t in &ts {
        wait_signal(t, sig::TERMINATED, 60_000, "a reader ended")?;
        sys::handle_close(t);
    }
    ensure_eq!(
        RD_ERR.load(Ordering::SeqCst),
        0,
        "a read answered a status other than OK or INTERRUPTED"
    );
    ensure!(
        RD_INTR.load(Ordering::SeqCst) > 0,
        "no read was interrupted while it waited for the hold"
    );
    let s = APP_STREAM.load(Ordering::SeqCst);
    let buf = APP_BUF.load(Ordering::SeqCst);
    sys::stream_seek(s, ast::SEEK_SET, 0);
    let iov = [buf, 4096u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, AT];
    let r = sys::stream_readv(s, args.as_ptr(), 32);
    ensure_eq!(
        (r.status, r.a1),
        (0, 4096),
        "the hold is free after the interrupts"
    );
    Ok(())
}

// ---- STR7: what a file's maker hears of its holders (`file_create`, NO_HOLDERS) ----

/// A file claimed explicitly (STR15): [`file`], then `vmo_create_maker`: the maker's handle (the source's rights and WAIT, the level NO_HOLDERS on it), with the plain handle closed. A size claims nothing.
fn claimed_file(pages: u64, resizable: bool, size: u64) -> Result<u64, Detail> {
    let plain = file(pages, resizable, size)?;
    let m = ok(sys::vmo_create_maker(plain, 0), "vmo_create_maker")?.a1 as u64;
    sys::handle_close(plain);
    Ok(m)
}

/// A File over `v` with the source's rights (as far as a File may have them), charged to the caller's job.
fn view(v: u64) -> Result<u64, Detail> {
    Ok(ok(
        sys::file_create(v, u64::from(Rights::SAME.0), 0),
        "file_create",
    )?
    .a1 as u64)
}

/// Whether the level NO_HOLDERS is up on `v` (read now).
fn level(v: u64) -> bool {
    sys::object_signals(v).a1 as u32 & sig::NO_HOLDERS != 0
}

/// Wait for the level to be up on `v`: the maker's wait on its own object, which a worker raises after the last close.
fn hears(v: u64, what: &str) -> Outcome {
    let r = wait_signal(v, sig::NO_HOLDERS, 5000, what)?;
    ensure!(
        r.a1 as u32 & sig::NO_HOLDERS != 0,
        "NO_HOLDERS is up: {what}"
    );
    Ok(())
}

/// The three counts of the VMO topic: (`outside`, `exec_out`, `write_out`).
fn counts(v: u64) -> Result<(u64, u64, u64), Detail> {
    // (STR20: a File answers the FILE topic, with the same three counts; the VMO topic on a File is WRONG_TYPE)
    if st(sys::object_get_info(
        v,
        rt::abi::info::VMO,
        &mut [0u8; rt::abi::info::VmoInfo::BYTES],
    )) == Some(S::WrongType)
    {
        let i = file_info(v)?;
        return Ok((i.outside, i.exec_out, i.write_out));
    }
    let i = vmo_info(v)?;
    Ok((i.outside, i.exec_out, i.write_out))
}

/// A file server hears when the last client handle goes: the maker's object has the level up while nothing outside holds the file; a view, a stream made from it and a PRIVATE child
/// each take it down, and it is up again, and the wait ends, after the last of them is closed. `exec_out` and `write_out` are exact when the closing call returns.
pub fn a_file_server_hears_when_the_last_client_handle_goes() -> Outcome {
    let v = claimed_file(2, true, 100)?;
    ensure!(level(v), "a file nobody holds shows NO_HOLDERS");
    ensure_eq!(counts(v)?, (0, 0, 0), "no holder yet");
    // (a view, rights as the source's: it can write, it cannot execute: the source had no EXECUTE either)
    let a = view(v)?;
    ensure!(
        !level(v),
        "a view takes the level down in the call that makes it"
    );
    // (the handle `vmo_create` makes has EXECUTE, so a view made with the source's rights has it too)
    ensure_eq!(
        counts(v)?,
        (1, 1, 1),
        "the view is counted, with what it can do"
    );
    // (a read-only view: counted, not as a writer)
    let ro = ok(
        sys::file_create(
            v,
            u64::from(Rights::READ.0 | Rights::DUPLICATE.0 | Rights::INSPECT.0),
            0,
        ),
        "a read-only view",
    )?
    .a1 as u64;
    ensure_eq!(
        counts(v)?,
        (2, 1, 1),
        "two views, one writer, one that can execute"
    );
    let s = stream(a, ast::READ | ast::WRITE)?;
    ensure_eq!(counts(v)?, (3, 1, 2), "a stream made from a view");
    // (a stream made from the maker's own object is not outside: it is the maker's)
    let own = stream(v, ast::READ)?;
    ensure_eq!(counts(v)?.0, 3, "the maker's own stream is not counted");
    let child = ok(
        sys::file_copy(ro, 0, 4096, 0, 0),
        "a private copy of a File",
    )?
    .a1 as u64;
    ensure_eq!(counts(v)?.0, 4, "a PRIVATE child of a view is counted");
    sys::handle_close(a);
    ensure_eq!(
        counts(v)?.0,
        3,
        "closing a view does not close its stream: the stream holds the VMO, and counts itself"
    );
    sys::handle_close(s);
    sys::handle_close(ro);
    ensure_eq!(counts(v)?, (1, 0, 0), "only the child holds");
    ensure!(!level(v), "the child still holds the file");
    sys::handle_close(child);
    ensure_eq!(
        counts(v)?,
        (0, 0, 0),
        "the last close gave every count back before it returned"
    );
    hears(v, "the last client handle went")?;
    sys::handle_close(own);
    Ok(())
}

/// A mapping alone keeps a file held: the view is closed and the mapping stays, so the file is held; the unmap is the last holder going, and the maker hears it. A mapping of an executable view
/// is counted in `exec_out` until it goes, and a writable one in `write_out`.
pub fn a_mapping_alone_keeps_a_file_held() -> Outcome {
    let v = claimed_file(2, true, 4096)?;
    let w = view(v)?;
    let at = ok(
        sys::process_map_anywhere(me()?, w, 0, 4096, PF_R | PF_W | MW),
        "map through the view",
    )?
    .a1 as u64;
    sys::handle_close(w);
    ensure_eq!(
        counts(v)?,
        (1, 0, 1),
        "the mapping holds the file after its view is closed"
    );
    ensure!(!level(v), "a mapping alone keeps the file held");
    // (part of it unmapped: a split is one region more, and both halves are counted until the rest goes)
    let w2 = view(v)?;
    let at2 = ok(
        sys::process_map_anywhere(me()?, w2, 0, 2 * 4096, PF_R | MW),
        "a read-only mapping of two pages through another view",
    )?
    .a1 as u64;
    sys::handle_close(w2);
    ensure_eq!(counts(v)?, (2, 0, 1), "two mappings");
    ok(
        sys::process_unmap_range(me()?, at2 + 4096, 4096),
        "unmap the second page",
    )?;
    ensure_eq!(counts(v)?, (2, 0, 1), "a split mapping is still one holder");
    ok(sys::process_unmap(me()?, at2), "unmap the first")?;
    ensure_eq!(counts(v)?, (1, 0, 1), "the second mapping gone");
    ensure!(!level(v), "one mapping still holds the file");
    ok(sys::process_unmap(me()?, at), "unmap the last")?;
    ensure_eq!(
        counts(v)?,
        (0, 0, 0),
        "the unmap gave the last count back before it returned"
    );
    hears(v, "the last mapping went")?;
    // (a mapping through the maker's own object is not outside)
    let own = ok(
        sys::process_map_anywhere(me()?, v, 0, 4096, PF_R | MW),
        "map through the maker's own object",
    )?
    .a1 as u64;
    ensure_eq!(counts(v)?.0, 0, "the maker's own mapping is not counted");
    ensure!(level(v), "the level stays up over it");
    ok(sys::process_unmap(me()?, own), "unmap it")?;
    Ok(())
}

/// A killed client's holds are given back: a never-started process is given a copy of the table, with Files, a stream and a mapping through a File in it; it is killed, and the maker hears
/// it once the teardown has closed them.
pub fn a_killed_clients_holds_are_given_back() -> Outcome {
    let v = claimed_file(1, true, 100)?;
    let a = view(v)?;
    let s = stream(a, ast::READ)?;
    let m = ok(
        sys::process_map_anywhere(me()?, a, 0, 4096, PF_R | MW),
        "map through a view",
    )?
    .a1 as u64;
    let p = proc_create()?;
    let src = me()?;
    ok(
        sys::process_clone_handles(src, p),
        "give the child a copy of the table",
    )?;
    sys::handle_close(src);
    // (ours closed and unmapped: what the child holds is the holder now, a copy of every handle)
    sys::handle_close(a);
    sys::handle_close(s);
    ok(sys::process_unmap(me()?, m), "unmap ours")?;
    let held = counts(v)?;
    ensure!(
        held.0 >= 2,
        "the child's copies hold the file ({} outside)",
        held.0
    );
    ensure!(!level(v), "the child holds the file");
    ok(sys::process_kill(p, 5), "kill the child")?;
    wait_ended(p, 20_000)?;
    sys::handle_close(p);
    hears(v, "the killed client's holds were given back")?;
    ensure_eq!(counts(v)?, (0, 0, 0), "nothing held after the kill");
    Ok(())
}

/// T390: a PRIVATE writable copy of a File, forked (`process_clone_region` SNAPSHOT puts a hidden node over the copy and hangs the fork's region under it): the file's maker hears
/// NO_HOLDERS once, whichever of the two ends first. The copy is counted until its last reference goes, and the fork's region (a SNAPSHOT of a counted copy) shows the file's pages
/// too, so it is counted as long as it lives: the count is 2 while both live, 1 after the first of them ends, and 0 after the second, with the level up.
fn a_forked_private_mapping_case(parent_first: bool) -> Outcome {
    let v = claimed_file(2, true, 8192)?;
    let w = view(v)?;
    let c = ok(
        sys::file_copy(w, 0, 8192, 0, rt::abi::file_copy_flags::WRITABLE),
        "a private copy of a File",
    )?
    .a1 as u64;
    let at = ok(
        sys::process_map_anywhere(me()?, c, 0, 8192, PF_R | PF_W | MW),
        "map the copy",
    )?
    .a1 as u64;
    // (STR20: a copy is a File, written through its mapping only)
    // SAFETY: `at` is the start of the 8192-byte writable mapping made just above.
    unsafe { core::ptr::write_volatile(at as *mut u8, 7) };
    sys::handle_close(w);
    ensure_eq!(counts(v)?.0, 1, "the copy holds the file");
    // (the fork: the child process gets a SNAPSHOT of the region)
    let p = proc_create()?;
    ok(
        sys::process_clone_region(me()?, p, at, rt::abi::clone_mode::SNAPSHOT),
        "fork the region",
    )?;
    ensure_eq!(
        counts(v)?.0,
        2,
        "the fork's region is counted as well as the copy"
    );
    ensure!(!level(v), "the file is held");
    let end_copy = |at: u64| -> Outcome {
        sys::handle_close(c);
        ok(sys::process_unmap(me()?, at), "unmap the copy")?;
        Ok(())
    };
    let end_fork = || -> Outcome {
        ok(sys::process_kill(p, 5), "end the fork")?;
        wait_ended(p, 20_000)?;
        sys::handle_close(p);
        Ok(())
    };
    if parent_first {
        end_copy(at)?;
        ensure_eq!(counts(v)?.0, 1, "the fork holds the file after its parent");
        ensure!(!level(v), "the fork still holds the file");
        end_fork()?;
    } else {
        end_fork()?;
        ensure_eq!(counts(v)?.0, 1, "the copy holds the file after the fork");
        ensure!(!level(v), "the copy still holds the file");
        end_copy(at)?;
    }
    hears(v, "the last of the copy and the fork went")?;
    ensure_eq!(
        counts(v)?,
        (0, 0, 0),
        "every count was given back (parent first: {parent_first})"
    );
    Ok(())
}

/// T390: see `a_forked_private_mapping_case`: the parent first (which leaked the count) and the child first.
pub fn a_forked_private_mapping_lets_the_file_go() -> Outcome {
    a_forked_private_mapping_case(true)?;
    a_forked_private_mapping_case(false)
}

/// STR23 (OD446): a hundred forks of a process whose private mapping of a file (a pager above it) is written between the forks do not deepen the chain: the copy's chain stays at most two links
/// deep (the shallow plan takes a source that is the copy's own, as it does over anonymous memory; a pager above the copy no longer makes each fork a layer), every region of every fork is counted as a holder
/// of the file, and the file's maker hears NO_HOLDERS once, after the last of the copy and the forks is gone.
pub fn a_hundred_forks_do_not_deepen_the_chain() -> Outcome {
    const FORKS: usize = 100;
    let (pager, _ch, v) = file_pager(4 * FP_PAGE)?;
    for page in 0..4 {
        fp_supply(pager, v, page, 0x40 + page as u8)?;
    }
    let w = view(v)?;
    let c = ok(
        sys::file_copy(w, 0, 4 * FP_PAGE, 0, rt::abi::file_copy_flags::WRITABLE),
        "a private copy of a file with a pager",
    )?
    .a1 as u64;
    sys::handle_close(w);
    let at = ok(
        sys::process_map_anywhere(me()?, c, 0, 4 * FP_PAGE, PF_R | PF_W | MW),
        "map the copy",
    )?
    .a1 as u64;
    let me = me()?;
    let mut kids = Vec::with_capacity(FORKS);
    let mut deepest = 0;
    for i in 0..FORKS {
        // (the parent writes a page between forks: the first page, then the others in turn; the copy's own pages are fixed by each SNAPSHOT)
        // SAFETY: `at` is the start of the 4-page writable mapping made above.
        unsafe { core::ptr::write_volatile((at + (i as u64 % 4) * FP_PAGE) as *mut u8, i as u8) };
        let p = proc_create()?;
        ok(
            sys::process_clone_region(me, p, at, rt::abi::clone_mode::SNAPSHOT),
            "fork the region",
        )?;
        kids.push(p);
        deepest = deepest.max(sys::debug_stat2(396, c));
    }
    println!("a hundred forks: the copy's chain was at most {deepest} link(s) deep");
    ensure!(
        deepest <= 2,
        "the copy's chain was {deepest} links deep after {FORKS} forks of a mapping with a pager above it"
    );
    ensure_eq!(
        counts(v)?.0,
        FORKS as u64 + 1,
        "the copy and every fork's region hold the file"
    );
    ensure!(!level(v), "the file is held");
    for p in kids {
        ok(sys::process_kill(p, 5), "end a fork")?;
        wait_ended(p, 20_000)?;
        sys::handle_close(p);
    }
    ensure_eq!(counts(v)?.0, 1, "the copy alone holds the file");
    ok(sys::process_unmap(me, at), "unmap the copy")?;
    sys::handle_close(c);
    hears(v, "the last of the copy and the forks went")?;
    ensure_eq!(counts(v)?, (0, 0, 0), "every count was given back");
    Ok(())
}

/// The pages of the file the fork tests use: the parent writes more than 16 of them.
const FK_PAGES: u64 = 20;
static FK_AT: AtomicU64 = AtomicU64::new(0);
static FK_VAL: AtomicU64 = AtomicU64::new(0);
static FK_DONE: AtomicU32 = AtomicU32::new(0);

/// One load of the byte at `FK_AT` (a page that may be nobody's: the fault waits for the pager), the value left in `FK_VAL`.
extern "C" fn fk_loader(_: usize) -> ! {
    // SAFETY: the test cloned a mapping over this address into this process and keeps it until the thread has ended.
    let b = unsafe { core::ptr::read_volatile(FK_AT.load(Ordering::SeqCst) as *const u8) };
    FK_VAL.store(u64::from(b), Ordering::SeqCst);
    FK_DONE.store(1, Ordering::SeqCst);
    sys::thread_exit(0)
}

/// The fork of a private copy of a pager's file, with a running process as the parent: a File of four pages (page `p` supplied with `0x40 + p`) made a writable private copy of, the copy
/// mapped by a `mapper` process (the parent; it writes page 1), and the mapper's region cloned by SNAPSHOT into this process (the child, which can read its own memory: a fault in it
/// waits for the pager, whose requests this thread answers). Returns (maker handle of the file, pager, request channel, the mapper, the child's address).
fn fork_of_a_pagers_copy() -> Result<(u64, u64, u64, Mapper, u64), Detail> {
    // (the mapper is a program of the image the suite fetches first; a boot narrowed to this test fetches it here)
    if IMAGE.load(Ordering::Relaxed) == 0 {
        fetch_the_program_image()?;
    }
    let (pager, ch, v) = file_pager(FK_PAGES * FP_PAGE)?;
    for page in 0..FK_PAGES {
        fp_supply(pager, v, page, 0x40 + page as u8)?;
    }
    let w = view(v)?;
    let c = ok(
        sys::file_copy(
            w,
            0,
            FK_PAGES * FP_PAGE,
            0,
            rt::abi::file_copy_flags::WRITABLE,
        ),
        "a private copy of a file with a pager",
    )?
    .a1 as u64;
    sys::handle_close(w);
    let m = start_mapper(c)?;
    sys::handle_close(c);
    ensure!(m.writable, "the mapper maps the copy writable");
    // (the mapper's mapping of the copy: the region of four pages, read-write)
    let mut base = 0;
    let mut at = 0;
    for _ in 0..4096 {
        let mut rec = [0u64; 8];
        let r = sys::process_map_info(m.proc, at, &mut rec);
        if r.status != 0 || rec[1] == 0 {
            break;
        }
        if rec[1] == FK_PAGES * FP_PAGE && rec[2] & 3 == 3 {
            ensure_eq!(base, 0, "one region of the copy's size in the mapper");
            base = rec[0];
        }
        if r.a1 == 0 {
            break;
        }
        at = r.a1 as u64;
    }
    ensure!(base != 0, "the mapper's mapping of the copy was found");
    ensure_eq!(m.cmd(b'R', 0, 0)?, Some(0x40), "the mapper reads page 0");
    ensure_eq!(
        m.cmd(b'W', FP_PAGE + 1, 0x77)?,
        Some(1),
        "the mapper writes page 1"
    );
    // (pages 3 to the last: with page 1, more than 16 pages of the copy's own, so the fork makes a hidden node over the copy and does not take the shallow plan)
    for page in 3..FK_PAGES {
        ensure_eq!(
            m.cmd(b'W', page * FP_PAGE, 0x60)?,
            Some(1),
            "the mapper writes a page of its own"
        );
    }
    ensure_eq!(counts(v)?.0, 1, "the copy holds the file");
    ok(
        sys::process_clone_region(m.proc, me()?, base, rt::abi::clone_mode::SNAPSHOT),
        "fork the mapper's region into this process",
    )?;
    ensure_eq!(
        counts(v)?.0,
        2,
        "the fork's region is counted as well as the copy"
    );
    ensure!(!level(v), "the file is held");
    Ok((v, pager, ch, m, base))
}

/// The byte at `at` of the fork's region, read as a thread of this process (the fault of a page nobody holds waits for the pager).
fn fk_byte(at: u64) -> Result<u8, Detail> {
    FK_AT.store(at, Ordering::SeqCst);
    FK_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(fk_loader, 0)?;
    wait_signal(t, sig::TERMINATED, 3000, "the loader ends")?;
    sys::handle_close(t);
    ensure_eq!(FK_DONE.load(Ordering::SeqCst), 1, "the load finished");
    Ok(FK_VAL.load(Ordering::SeqCst) as u8)
}

/// STR23 (the ticket's "an unwritten page read after a reclaim comes from the pager"): a fork of a private copy of a pager's file; the server's decommit (the deterministic stand-in for a
/// reclaim, as in `a_written_back_page_above_a_hole_is_asked_for_again_after_a_decommit`) takes page 2, which neither the copy nor the fork has written; the fork reads it: the pager is asked once, for
/// that page, and what it supplies is what the fork reads, and the parent's next read of it asks nothing more. The page each wrote is its own (the parent's page 1 is not the fork's).
pub fn an_unwritten_page_of_a_forked_copy_comes_from_the_pager_after_a_reclaim() -> Outcome {
    let (v, pager, ch, m, base) = fork_of_a_pagers_copy()?;
    let end = |m: Mapper| {
        sys::process_kill(m.proc, 5);
        let _ = wait_ended(m.proc, 20_000);
    };
    ensure_eq!(
        fk_byte(base + FP_PAGE + 1)?,
        0x77,
        "the fork sees the parent's write to page 1 made before the fork"
    );
    ensure_eq!(
        m.cmd(b'W', FP_PAGE + 2, 0x55)?,
        Some(1),
        "the parent writes page 1 again"
    );
    ensure_eq!(
        fk_byte(base + FP_PAGE + 2)?,
        0x41,
        "the fork does not see the parent's write made after it (the file's byte)"
    );
    ensure_eq!(fk_byte(base)?, 0x40, "the fork reads page 0, the file's");
    ok(
        sys::vmo_decommit(v, 2 * FP_PAGE, FP_PAGE),
        "the server's decommit of page 2",
    )?;
    fp_no_request(ch, "the decommit asks nothing")?;
    FK_AT.store(base + 2 * FP_PAGE, Ordering::SeqCst);
    FK_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(fk_loader, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (FP_KEY, 2 * FP_PAGE, FP_PAGE, rt::abi::pager::READ),
        "one READ, for the page nobody wrote"
    );
    fp_supply(pager, v, 2, 0x99)?;
    wait_signal(t, sig::TERMINATED, 3000, "the fork's read ends")?;
    sys::handle_close(t);
    ensure_eq!(
        FK_VAL.load(Ordering::SeqCst),
        0x99,
        "the fork reads what the pager supplied"
    );
    ensure_eq!(
        m.cmd(b'R', 2 * FP_PAGE, 0)?,
        Some(0x99),
        "the parent reads the same page: the file's"
    );
    fp_no_request(ch, "and nothing more was asked")?;
    ensure_eq!(
        m.cmd(b'R', FP_PAGE + 1, 0)?,
        Some(0x77),
        "the parent's own page is its own"
    );
    end(m);
    ok(sys::process_unmap(me()?, base), "unmap the fork's region")?;
    hears(v, "the last of the copy and the fork went")?;
    ensure_eq!(counts(v)?, (0, 0, 0), "every count was given back");
    for h in [v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR23 (the ticket's "the parent exits first and the child still reads; then the server hears NO_HOLDERS once"): the same fork over a pager's file, ended in each order. The first end leaves the
/// count at 1 and the level down, the survivor still reads its pages, and the file's maker hears NO_HOLDERS after the last, with every count back.
fn a_forked_private_mapping_over_a_pagers_file_case(parent_first: bool) -> Outcome {
    let (v, pager, ch, m, base) = fork_of_a_pagers_copy()?;
    if parent_first {
        sys::process_kill(m.proc, 5);
        wait_ended(m.proc, 20_000)?;
        ensure_eq!(counts(v)?.0, 1, "the fork holds the file after its parent");
        ensure!(!level(v), "the fork still holds the file");
        ensure_eq!(
            fk_byte(base + 2 * FP_PAGE + 3)?,
            0x42,
            "the fork reads a page of the file after the parent has gone"
        );
        ok(sys::process_unmap(me()?, base), "end the fork's region")?;
    } else {
        ok(sys::process_unmap(me()?, base), "end the fork's region")?;
        ensure_eq!(counts(v)?.0, 1, "the copy holds the file after the fork");
        ensure!(!level(v), "the copy still holds the file");
        ensure_eq!(
            m.cmd(b'R', 2 * FP_PAGE + 3, 0)?,
            Some(0x42),
            "the parent reads a page of the file after the fork has gone"
        );
        sys::process_kill(m.proc, 5);
        wait_ended(m.proc, 20_000)?;
    }
    hears(v, "the last of the copy and the fork went")?;
    ensure_eq!(
        counts(v)?,
        (0, 0, 0),
        "every count was given back (parent first: {parent_first})"
    );
    fp_no_request(ch, "no request in all of it")?;
    for h in [v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR23: see `a_forked_private_mapping_over_a_pagers_file_case`: the parent first and the child first.
pub fn a_forked_private_mapping_over_a_pagers_file_lets_it_go() -> Outcome {
    a_forked_private_mapping_over_a_pagers_file_case(true)?;
    a_forked_private_mapping_over_a_pagers_file_case(false)
}

/// A view made after the signal lowers it: the maker has heard the last go and not closed yet; a new view takes the level down at once, before the call returns, and the maker's wait is
/// armed again (it hears the second last close, and the level it saw before is not a stale one).
pub fn a_view_made_after_the_signal_lowers_it() -> Outcome {
    let v = claimed_file(1, true, 100)?;
    for round in 0..20 {
        let a = view(v)?;
        ensure!(
            !level(v),
            "round {round}: the view lowered the level in its own call"
        );
        sys::handle_close(a);
        hears(v, "the last close")?;
        let b = view(v)?;
        ensure!(
            !level(v),
            "round {round}: a view made after the signal lowers it"
        );
        sys::handle_close(b);
        hears(v, "the second last close")?;
    }
    // (the maker's own handle closed while holders remain: the file keeps them, nobody is told: no maker)
    let c = view(v)?;
    sys::handle_close(v);
    ensure_eq!(counts(c)?.0, 1, "the view still holds the file");
    sys::handle_close(c);
    Ok(())
}

/// `file_create`'s argument checks, in the order of SYSCALLS.md.
pub fn file_create_checks_its_arguments() -> Outcome {
    let v = claimed_file(1, true, 100)?;
    ensure_eq!(
        st(sys::file_create(0xdead_0000, u64::from(Rights::SAME.0), 0)),
        Some(S::BadHandle),
        "a handle that is not there"
    );
    let e = event()?;
    ensure_eq!(
        st(sys::file_create(e, u64::from(Rights::SAME.0), 0)),
        Some(S::WrongType),
        "an event"
    );
    let plain = weaker(v, Rights::READ.0 | Rights::WRITE.0)?;
    ensure_eq!(
        st(sys::file_create(plain, u64::from(Rights::SAME.0), 0)),
        Some(S::AccessDenied),
        "a handle with no DUPLICATE"
    );
    let ro = weaker(v, Rights::READ.0 | Rights::DUPLICATE.0)?;
    ensure_eq!(
        st(sys::file_create(
            ro,
            u64::from(Rights::READ.0 | Rights::WRITE.0),
            0
        )),
        Some(S::AccessDenied),
        "rights the handle lacks"
    );
    ensure_eq!(
        st(sys::file_create(v, 1 << 21, 0)),
        Some(S::InvalidArgs),
        "a bit no VMO handle has"
    );
    let bare = ok(sys::vmo_create(1), "a VMO with no content size")?.a1 as u64;
    // (STR18: every VMO has a content size, so a plain VMO takes a view: its file record is made by the call)
    let plain_view = ok(
        sys::file_create(bare, u64::from(Rights::SAME.0), 0),
        "a view of a plain VMO",
    )?
    .a1 as u64;
    sys::handle_close(plain_view);
    let root = root_job()?;
    let tight = job_kb(root, u64::MAX, u64::MAX, 64, 16)?;
    ensure_eq!(
        st(sys::file_create(v, u64::from(Rights::SAME.0), tight)),
        Some(S::Quota),
        "a job that cannot pay for the object"
    );
    ensure_eq!(counts(v)?, (0, 0, 0), "nothing was counted by the refusals");
    ensure!(level(v), "the level did not move");
    Ok(())
}

/// The handles that can wait for NO_HOLDERS are the two a maker is made with (STR15): the one `pager_create_vmo` returns and the one `vmo_create_maker` returns. The handle `vmo_create` returns cannot
/// (ACCESS_DENIED), nor can a child's, a File's made with fewer rights or a duplicate narrowed below WAIT. And a PRIVATE child of a File that was made with EXECUTE counts in
/// `exec_out` until its last reference goes, so a server never reads "nothing runs from the file" while a child that can run it lives (the view that made it is closed first).
pub fn a_files_wait_right_is_the_makers_alone_and_a_child_that_can_run_it_is_counted() -> Outcome {
    let plain = file(2, true, 4096)?;
    ensure_eq!(
        st(sys::object_wait(plain, sig::NO_HOLDERS, 0)),
        Some(S::AccessDenied),
        "the handle vmo_create made cannot wait: it is no maker"
    );
    let v = ok(sys::vmo_create_maker(plain, 0), "vmo_create_maker")?.a1 as u64;
    ensure!(
        st(sys::object_wait(v, sig::NO_HOLDERS, 0)) != Some(S::AccessDenied),
        "the maker's handle can wait"
    );
    ensure_eq!(
        st(sys::object_wait(plain, sig::NO_HOLDERS, 0)),
        Some(S::AccessDenied),
        "and the handle it was made from still cannot"
    );
    // (the handle of a pager's VMO, a file, can wait: every one is a file's maker, STR22)
    let (_pager, _ch, fv) = file_pager(100)?;
    ensure!(
        st(sys::object_wait(fv, sig::NO_HOLDERS, 0)) != Some(S::AccessDenied),
        "the handle pager_create_vmo returns can wait"
    );
    let w = view(v)?;
    let narrow = weaker(v, Rights::READ.0 | Rights::DUPLICATE.0 | Rights::INSPECT.0)?;
    ensure_eq!(
        st(sys::object_wait(narrow, sig::NO_HOLDERS, 0)),
        Some(S::AccessDenied),
        "a duplicate without WAIT cannot wait"
    );
    let child = ok(sys::file_copy(w, 0, 4096, 0, 0), "a private copy of a File")?.a1 as u64;
    ensure_eq!(
        st(sys::object_wait(child, sig::NO_HOLDERS, 0)),
        Some(S::AccessDenied),
        "a copy's handle never has WAIT"
    );
    ensure_eq!(
        counts(v)?,
        (2, 2, 1),
        "the view and the child that can execute"
    );
    sys::handle_close(w);
    ensure_eq!(
        counts(v)?,
        (1, 1, 0),
        "the view's close leaves the child: it holds the file and can run it"
    );
    ensure!(!level(v), "the child holds the file");
    sys::handle_close(child);
    ensure_eq!(counts(v)?, (0, 0, 0), "the child's close gave it back");
    hears(v, "the child went")?;
    sys::handle_close(narrow);
    Ok(())
}

// ---- STR15: the file maker is claimed explicitly ----

/// `vmo_create_maker(v, 0)`: the maker's handle.
fn maker(v: u64) -> Result<u64, Detail> {
    Ok(ok(sys::vmo_create_maker(v, 0), "vmo_create_maker")?.a1 as u64)
}

/// A file VMO a pager made at its final size never calls `vmo_set_content_size`, and is its maker from the moment the call returns: the level is up at once, a view takes it down, and the view's close raises it
/// and ends the maker's wait. (Before STR15 nothing claimed such a file: the level never rose and its server heard nothing.)
pub fn a_file_vmo_made_at_its_final_size_hears_no_holders() -> Outcome {
    let (_pager, _ch, v) = file_pager(100)?;
    ensure!(
        level(v),
        "the maker of a FILE VMO shows the level the moment pager_create_vmo returns, with no content size ever set"
    );
    for round in 0..5 {
        let a = view(v)?;
        ensure!(
            !level(v),
            "round {round}: the view lowered the level in its own call"
        );
        sys::handle_close(a);
        hears(v, "the last view closed")?;
    }
    // (a second claim of it is refused: it is claimed already, and no other non-File object of it exists)
    ensure_eq!(
        st(sys::vmo_create_maker(v, 0)),
        Some(S::BadState),
        "a FILE VMO has its maker"
    );
    Ok(())
}

/// An ordinary file has no maker until `vmo_create_maker`: a size and a view change no level on it; the claim reads the count its own section sees (a view held before it lowers the level at once), and then a view
/// lowers the level and its close raises it.
pub fn an_ordinary_file_is_claimed_explicitly() -> Outcome {
    let plain = file(1, true, 100)?;
    ensure!(!level(plain), "a size claims nothing: no maker, no level");
    let early = view(plain)?;
    let m = maker(plain)?;
    ensure!(
        !level(m),
        "a view was out when the claim read the count: the level is down"
    );
    ensure_eq!(counts(m)?.0, 1, "the early view is counted");
    sys::handle_close(early);
    hears(m, "the early view's close, after the claim")?;
    let a = view(m)?;
    ensure!(!level(m), "a view lowers it");
    sys::handle_close(a);
    hears(m, "the view's close")?;
    // (the plain handle is not the maker: it shows no level, whatever happens)
    let b = view(plain)?;
    sys::handle_close(b);
    ensure!(
        !level(plain),
        "the handle the maker was made from is not the maker"
    );
    Ok(())
}

/// A server handed a VMO it did not make adopts it: a handle with RESIZE and DUPLICATE that came through a channel claims, and hears the last view close. (The receiver is the same process: the call looks at
/// the handle's rights and object, not at who holds it.)
pub fn a_server_adopts_a_file_it_did_not_make() -> Outcome {
    let v = file(1, true, 100)?;
    let ch = ok(sys::channel_create(), "channel_create")?;
    let (a, b) = (ch.a1 as u64, ch.a2 as u64);
    let sent = weaker(v, Rights::SAME.0)?;
    let hs = [sent];
    ok(
        sys::channel_write(a, [0u8; 1].as_ptr(), 1, hs.as_ptr(), 1),
        "send the VMO",
    )?;
    let mut got = [0u64; 1];
    let mut bytes = [0u8; 8];
    let r = ok(
        sys::channel_read(b, bytes.as_mut_ptr(), 8, got.as_mut_ptr(), 1),
        "receive the VMO",
    )?;
    ensure_eq!(r.a2, 1, "one handle came");
    let theirs = got[0];
    let m = maker(theirs)?;
    ensure!(
        level(m),
        "the adopter's level is up: nothing holds the file"
    );
    let w = view(m)?;
    ensure!(!level(m), "a view lowers it");
    sys::handle_close(w);
    hears(m, "the adopted file's last view closed")?;
    Ok(())
}

/// A maker's death is the destruction of its object, which a kill reaches before TERMINATED: after it the file has no maker, and a claim from another non-File object (the creator's own `vmo_create`
/// handle) re-adopts it **at once**: no BAD_STATE, the level down over the view that is out, up again at its close. The maker's only handle is in a child that was never started; the view is out
/// in the test.
pub fn a_file_is_re_adopted_after_its_maker_dies() -> Outcome {
    let plain = file(1, true, 100)?;
    let m = maker(plain)?;
    let p = proc_create()?;
    let src = me()?;
    ok(
        sys::process_clone_handles(src, p),
        "give the child a copy of the table",
    )?;
    sys::handle_close(src);
    // (the child's copy is the maker's only handle now)
    sys::handle_close(m);
    let a = view(plain)?;
    ensure_eq!(
        st(sys::vmo_create_maker(plain, 0)),
        Some(S::BadState),
        "the maker lives: its object is in the child"
    );
    ok(sys::process_kill(p, 7), "kill the child")?;
    wait_ended(p, 20_000)?;
    sys::handle_close(p);
    let m2 = maker(plain)?;
    ensure!(!level(m2), "the view is out: the new maker's level is down");
    sys::handle_close(a);
    hears(m2, "the view closed under the new maker")?;
    Ok(())
}

/// What a program can show of "a FILE VMO cannot be re-adopted": the maker's object is the file's only non-File object (`pager_create_vmo` made it; duplicates and transfers name it; `vmo_create_view` makes
/// Files, which are VIEW), so once its last handle is closed (here: ours, and the copy a never-started child held, which dies with the child) the only handles left are Files, and a view with every right it
/// can have is refused ACCESS_DENIED by `vmo_create_maker` with nothing changed. This does **not** show that the file's maker is gone (the ABI cannot observe that): the death itself is the host test
/// `after_the_makers_death_only_a_non_view_object_can_claim_the_file` (`ksys/tests/create_calls.rs`), which checks `file_server == None` and the refusal of a claim through a File.
pub fn a_file_vmo_cannot_be_re_adopted() -> Outcome {
    let (_pager, _ch, v) = file_pager(100)?;
    let p = proc_create()?;
    let src = me()?;
    ok(
        sys::process_clone_handles(src, p),
        "give the child a copy of the table",
    )?;
    sys::handle_close(src);
    let a = view(v)?;
    sys::handle_close(v);
    ok(sys::process_kill(p, 7), "kill the child")?;
    wait_ended(p, 20_000)?;
    sys::handle_close(p);
    ensure_eq!(
        st(sys::vmo_create_maker(a, 0)),
        Some(S::WrongType),
        "a File is never a maker, whatever rights it has"
    );
    ensure_eq!(
        counts(a)?.0,
        1,
        "nothing changed: the view still holds the file"
    );
    Ok(())
}

/// `vmo_create_maker`'s argument checks, in the order of SYSCALLS.md, with nothing made or counted by a refusal.
pub fn vmo_create_maker_checks_its_arguments() -> Outcome {
    let v = file(1, true, 100)?;
    ensure_eq!(
        st(sys::vmo_create_maker(0xdead_0000, 0)),
        Some(S::BadHandle),
        "a handle that is not there"
    );
    let e = event()?;
    ensure_eq!(
        st(sys::vmo_create_maker(e, 0)),
        Some(S::WrongType),
        "an event"
    );
    let no_resize = weaker(v, Rights::READ.0 | Rights::WRITE.0 | Rights::DUPLICATE.0)?;
    ensure_eq!(
        st(sys::vmo_create_maker(no_resize, 0)),
        Some(S::AccessDenied),
        "a handle with no RESIZE"
    );
    let resize = Rights::VMO.0 & !Rights::DUPLICATE.0;
    let no_dup = weaker(v, resize)?;
    ensure_eq!(
        st(sys::vmo_create_maker(no_dup, 0)),
        Some(S::AccessDenied),
        "a handle with no DUPLICATE"
    );
    let w = view(v)?;
    ensure_eq!(
        st(sys::vmo_create_maker(w, 0)),
        Some(S::WrongType),
        "a File with DUPLICATE (it never has RESIZE)"
    );
    sys::handle_close(w);
    // (the job's errors come before the state's: this VMO has no content size)
    let bare = ok(sys::vmo_create(1), "a VMO with no content size")?.a1 as u64;
    ensure_eq!(
        st(sys::vmo_create_maker(bare, 0xdead_0000)),
        Some(S::BadHandle),
        "a job handle that is not there"
    );
    ensure_eq!(
        st(sys::vmo_create_maker(bare, e)),
        Some(S::WrongType),
        "an event as the job"
    );
    let root = root_job()?;
    let plain_job = weaker(root, Rights::JOB.0 & !Rights::MANAGE.0)?;
    ensure_eq!(
        st(sys::vmo_create_maker(bare, plain_job)),
        Some(S::AccessDenied),
        "a job handle without MANAGE"
    );
    // (STR18: a plain VMO is a file with a content size: it is claimed, and a second claim is BAD_STATE)
    let bm = maker(bare)?;
    ensure_eq!(
        st(sys::vmo_create_maker(bare, 0)),
        Some(S::BadState),
        "a second claim of a plain VMO"
    );
    sys::handle_close(bm);
    let tight = job_kb(root, u64::MAX, u64::MAX, 64, 16)?;
    ensure_eq!(
        st(sys::vmo_create_maker(v, tight)),
        Some(S::Quota),
        "a job that cannot pay for the object"
    );
    // (a FILE VMO is claimed at creation)
    let (_pager, _ch, fv) = file_pager(100)?;
    ensure_eq!(
        st(sys::vmo_create_maker(fv, 0)),
        Some(S::BadState),
        "a FILE VMO has its maker already"
    );
    // (the claim, then a second while the maker lives)
    let m = maker(v)?;
    ensure_eq!(
        st(sys::vmo_create_maker(v, 0)),
        Some(S::BadState),
        "a second claim while the maker lives"
    );
    ensure_eq!(counts(m)?, (0, 0, 0), "nothing was counted by the refusals");
    ensure!(level(m), "the level did not move");
    Ok(())
}

/// A first `vmo_set_content_size` claims nothing (it did, before STR15: the first caller with RESIZE became the maker): the file has no maker, no level ever shows on the handle, and a later `vmo_create_maker`
/// succeeds (it is BAD_STATE if a size had claimed).
pub fn setting_a_size_claims_nothing() -> Outcome {
    let v = ok(
        sys::vmo_create_flags(1, 0, rt::abi::vmo_flags::RESIZABLE),
        "vmo_create",
    )?
    .a1 as u64;
    ok(sys::vmo_set_content_size(v, 10), "the first size")?;
    ok(sys::vmo_set_content_size(v, 50), "a later size")?;
    ok(sys::vmo_set_content_size(v, 0), "a size of 0")?;
    ensure!(
        !level(v),
        "a size raised no level on the handle that set it"
    );
    let a = view(v)?;
    sys::handle_close(a);
    ensure!(
        !level(v),
        "a view's close raised none either: the file has no maker"
    );
    let m = maker(v)?;
    ensure!(level(m), "the claim that follows is the first");
    Ok(())
}

// ---- STR3: file VMOs a pager made (`pager_create_vmo`): the end of the file, the old tail page, the cut.

const FP_KEY: u64 = 0x33;
const FP_PAGE: u64 = 4096;

/// A file VMO a pager made, `content` bytes long, with no page supplied: (pager, request channel, VMO).
fn file_pager(content: u64) -> Result<(u64, u64, u64), Detail> {
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    let v = ok(
        sys::pager_create_vmo(pager, FP_KEY, content, 0),
        "pager_create_vmo",
    )?
    .a1 as u64;
    Ok((pager, ch, v))
}

/// The pager supplies page `page` of `v` with `fill`.
fn fp_supply(pager: u64, v: u64, page: u64, fill: u8) -> Result<(), Detail> {
    let src = vmo(1)?;
    let bytes = [fill; 4096];
    ok(
        sys::vmo_write(src, 0, bytes.as_ptr(), 4096),
        "fill a source",
    )?;
    ok(
        sys::pager_supply(pager, v, page * FP_PAGE, FP_PAGE, src, 0),
        "pager_supply",
    )?;
    sys::handle_close(src);
    Ok(())
}

/// No request to read a page (or any but a notice of dirty pages, which a write sends) comes on `ch` within a few ticks; if one does, say what.
fn fp_no_request(ch: u64, what: &str) -> Result<(), Detail> {
    while request_waiting(ch, 20) {
        let (key, off, len, kind) = pager_request(ch)?;
        ensure!(
            kind == rt::abi::pager::WRITEBACK,
            "{what}: a request (key {key:#x}, offset {off}, length {len}, kind {kind}) came"
        );
    }
    Ok(())
}

/// What [`fp_dirty`] answers: the header's content size and `modified_ns`, then the dirty runs as (byte offset, byte length).
type FpDirty = (u64, u64, Vec<(u64, u64)>);

/// The header of `pager_query_dirty` over the whole of the first `pages` pages of a file VMO, and the runs after it: (content size, modified_ns, runs as (offset, length)).
fn fp_dirty(pager: u64, v: u64, pages: u64) -> Result<FpDirty, Detail> {
    let mut buf = [0u8; 16 + 16 * 8];
    let r = ok(
        sys::pager_query_dirty(pager, v, 0, pages * FP_PAGE, buf.as_mut_ptr(), 8),
        "pager_query_dirty",
    )?;
    let w = |i: usize| u64::from_le_bytes(buf[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
    let runs = (0..r.a1 as usize)
        .map(|i| (w(2 + 2 * i), w(3 + 2 * i)))
        .collect();
    Ok((w(0), w(1), runs))
}

static FP_V: AtomicU64 = AtomicU64::new(0);
static FP_S: AtomicU64 = AtomicU64::new(0);
static FP_OFF: AtomicU64 = AtomicU64::new(0);
static FP_LEN: AtomicU64 = AtomicU64::new(0);
static FP_BUF: AtomicU64 = AtomicU64::new(0);
static FP_DONE: AtomicU32 = AtomicU32::new(0);
static FP_STATUS: AtomicU64 = AtomicU64::new(0);
static FP_COUNT: AtomicU64 = AtomicU64::new(0);
/// The `a2` of the same call (STR25: every QUOTA of `stream_writev` names it, 0 unless a limit's count was read).
static FP_A2: AtomicU64 = AtomicU64::new(0);

/// One `stream_xfer` write of `FP_LEN` bytes of `FP_BUF` at `FP_OFF` on `FP_S`; the status and the count are left in `FP_STATUS` and `FP_COUNT`.
extern "C" fn fp_writer(_: usize) -> ! {
    let r = sys::stream_xfer(
        FP_S.load(Ordering::SeqCst),
        true,
        FP_BUF.load(Ordering::SeqCst) as *mut u8,
        FP_LEN.load(Ordering::SeqCst) as usize,
        FP_OFF.load(Ordering::SeqCst),
    );
    FP_STATUS.store(r.status as i64 as u64, Ordering::SeqCst);
    FP_COUNT.store(r.a1 as u64, Ordering::SeqCst);
    FP_A2.store(r.a2 as u64, Ordering::SeqCst);
    FP_DONE.store(1, Ordering::SeqCst);
    sys::thread_exit(0)
}

/// One `vmo_read` of `FP_LEN` bytes at `FP_OFF` of `FP_V` into `FP_BUF`; the status is left in `FP_STATUS`.
extern "C" fn fp_reader(_: usize) -> ! {
    let r = sys::vmo_read(
        FP_V.load(Ordering::SeqCst),
        FP_OFF.load(Ordering::SeqCst),
        FP_BUF.load(Ordering::SeqCst) as *mut u8,
        FP_LEN.load(Ordering::SeqCst) as usize,
    );
    FP_STATUS.store(r.status as i64 as u64, Ordering::SeqCst);
    FP_DONE.store(1, Ordering::SeqCst);
    sys::thread_exit(0)
}

/// A load at or past the end of a mapped file takes a PAGER fault and asks the pager for nothing; a kernel copy past it is INVALID_ARGS, also with no request; the page that holds the
/// end is asked for as any page is.
pub fn a_load_past_the_end_of_a_mapped_file_faults() -> Outcome {
    // two whole pages and ten bytes: three pages hold content, and page 3 is past the end
    let (pager, ch, v) = file_pager(2 * FP_PAGE + 10)?;
    ensure_eq!(
        sys::vmo_size(v).a1 as u64,
        1 << 38,
        "a file VMO has the largest size"
    );
    ensure_eq!(
        st(sys::vmo_set_size(v, 4 * FP_PAGE)),
        Some(S::AccessDenied),
        "no call changes it"
    );
    // (the call's own checks: `bytes` is at most the largest size, an unknown bit is refused; 0 bytes is a file of no content; the removed flags are `a_pagers_vmo_is_always_a_file`'s)
    let fl = 0;
    ensure_eq!(
        st(sys::pager_create_vmo(pager, FP_KEY, (1 << 38) + 1, fl)),
        Some(S::InvalidArgs),
        "a content size above the largest size"
    );
    ensure_eq!(
        st(sys::pager_create_vmo(pager, FP_KEY, 0, fl | 1 << 20)),
        Some(S::InvalidArgs),
        "an unknown flag bit"
    );
    ensure_eq!(
        st(sys::vmo_set_content_size(v, (1 << 38) + 1)),
        Some(S::InvalidArgs),
        "a content size above the largest size, by the call"
    );
    let empty = ok(sys::pager_create_vmo(pager, FP_KEY, 0, fl), "an empty file")?.a1 as u64;
    sys::handle_close(empty);
    let mut b = [0u8; 8];
    ensure_eq!(
        st(sys::vmo_read(v, 3 * FP_PAGE, b.as_mut_ptr(), 8)),
        Some(S::InvalidArgs),
        "a kernel copy past the end"
    );
    ensure_eq!(
        st(sys::vmo_write(v, 3 * FP_PAGE, b.as_ptr(), 8)),
        Some(S::InvalidArgs),
        "a write through the handle past the end"
    );
    let (p, _m) = pager_reader(v)?;
    wait_ended(p, 2000)?;
    ensure_eq!(
        sys::process_exit_code(p).a1 as i64,
        i64::from(rt::abi::arch::fault::exit_code(rt::abi::arch::fault::PAGER)),
        "the reader of page 3 ended with a PAGER fault"
    );
    fp_no_request(ch, "a page past the end")?;
    // (the page that holds the end is asked for: a reader of page 2 waits and the pager sees the request)
    FP_V.store(v, Ordering::SeqCst);
    FP_OFF.store(2 * FP_PAGE, Ordering::SeqCst);
    FP_LEN.store(8, Ordering::SeqCst);
    FP_BUF.store(buf_map(8, 0)? as u64, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(fp_reader, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (FP_KEY, 2 * FP_PAGE, FP_PAGE, rt::abi::pager::READ),
        "page 2, which holds the end, is asked for"
    );
    fp_supply(pager, v, 2, 0x44)?;
    wait_signal(t, sig::TERMINATED, 2000, "the reader ends")?;
    sys::handle_close(t);
    ensure_eq!(FP_STATUS.load(Ordering::SeqCst), 0, "and the read goes on");
    for h in [v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR16: a write that grows a file whose old tail page is not in memory (the content ends inside page 1, which nobody supplied) asks the pager for **nothing**: the pages it makes past the end
/// and the gap are the kernel's zeros, and the old tail's bytes past the old end are zeros whatever the pager keeps. (STR3 asked for the old tail page, once.) A later read of the tail asks for the
/// page, which the pager holds below the old end, and the kernel zeroes what it supplies from the old end.
pub fn a_growing_write_asks_for_the_old_tail_page_at_most() -> Outcome {
    let (pager, ch, v) = file_pager(FP_PAGE + 1000)?;
    let s = stream(v, ast::WRITE)?;
    FP_S.store(s, Ordering::SeqCst);
    FP_OFF.store(FP_PAGE + 1000 + 4 * FP_PAGE, Ordering::SeqCst);
    FP_LEN.store(10, Ordering::SeqCst);
    FP_BUF.store(buf_map(10, 0x5a)? as u64, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(fp_writer, 0)?;
    wait_signal(
        t,
        sig::TERMINATED,
        2000,
        "the writer ends with no request to wait for",
    )?;
    sys::handle_close(t);
    ensure_eq!(
        (
            FP_STATUS.load(Ordering::SeqCst),
            FP_COUNT.load(Ordering::SeqCst)
        ),
        (0, 10),
        "the write"
    );
    fp_no_request(
        ch,
        "no request: not for the old tail, nor for the pages the write made past the end",
    )?;
    ensure_eq!(
        end_of(s)?,
        FP_PAGE + 1000 + 4 * FP_PAGE + 10,
        "the file's size"
    );
    // the old tail: a read asks for page 1 (it holds the pager's bytes below the old end), once, and what the pager keeps past that end reads as zeros
    FP_V.store(v, Ordering::SeqCst);
    FP_OFF.store(FP_PAGE, Ordering::SeqCst);
    FP_LEN.store(FP_PAGE, Ordering::SeqCst);
    FP_BUF.store(buf_map(FP_PAGE, 0xee)? as u64, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    FP_STATUS.store(1, Ordering::SeqCst);
    let t = new_thread(fp_reader, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (FP_KEY, FP_PAGE, FP_PAGE, rt::abi::pager::READ),
        "the reader asks for the old tail page"
    );
    fp_supply(pager, v, 1, 0x55)?;
    wait_signal(t, sig::TERMINATED, 2000, "the reader ends")?;
    sys::handle_close(t);
    ensure_eq!(FP_STATUS.load(Ordering::SeqCst), 0, "the read");
    // SAFETY: the buffer is `FP_PAGE` bytes `buf_map` made and the reader has ended.
    let got = unsafe {
        core::slice::from_raw_parts(FP_BUF.load(Ordering::SeqCst) as *const u8, FP_PAGE as usize)
    };
    ensure!(
        got[..1000].iter().all(|&b| b == 0x55),
        "the pager's bytes below the old end"
    );
    ensure!(
        got[1000..].iter().all(|&b| b == 0),
        "the bytes the pager's page held past the old end are zeros"
    );
    let rs = stream(v, ast::READ)?;
    let mut got = [0u8; 10];
    let r = sys::stream_xfer(
        rs,
        false,
        got.as_mut_ptr(),
        10,
        FP_PAGE + 1000 + 4 * FP_PAGE,
    );
    ensure_eq!((r.status, r.a1), (0, 10), "read the new bytes");
    ensure_eq!(got, [0x5au8; 10], "as they were written");
    fp_no_request(ch, "nothing more was asked")?;
    for h in [rs, s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A file with a PRIVATE child and a mapping is cut: the length goes at once, the pages past it go (dirty ones too), the child and the mapping are not a reason to refuse, and the
/// pager is told the new size by the query's header and asked for nothing.
pub fn a_file_mapped_privately_can_be_cut() -> Outcome {
    let me = me()?;
    let (pager, ch, v) = file_pager(4 * FP_PAGE)?;
    for p in 0..4 {
        fp_supply(pager, v, p, 0x11 + p as u8)?;
    }
    let one = [0xeeu8; 1];
    ensure_eq!(
        st(sys::vmo_write(v, 3 * FP_PAGE + 5, one.as_ptr(), 1)),
        Some(S::Ok),
        "dirty page 3"
    );
    // (STR20: the private copy is of a File over the file, a File itself: it is read through its mapping)
    let fv = view(v)?;
    let child = ok(sys::file_copy(fv, 0, 4 * FP_PAGE, 0, 0), "a private copy")?.a1 as u64;
    ensure_eq!(
        st(sys::process_map(
            me,
            v,
            PG_MAP,
            0,
            4 * FP_PAGE,
            PF_R | PF_W | MW
        )),
        Some(S::Ok),
        "map the file"
    );
    // (the walk of the cut has mappings to take down: the file's, and the child's, with their pages touched)
    ensure_eq!(
        st(sys::process_map(
            me,
            child,
            PG_MAP + 8 * FP_PAGE,
            0,
            4 * FP_PAGE,
            PF_R | MW
        )),
        Some(S::Ok),
        "map the child"
    );
    // SAFETY: both mappings were just made readable over four pages of a file whose pages 0..3 the pager supplied.
    let seen = unsafe {
        (
            core::ptr::read_volatile((PG_MAP + 3 * FP_PAGE) as *const u8),
            core::ptr::read_volatile((PG_MAP + 8 * FP_PAGE + 3 * FP_PAGE) as *const u8),
        )
    };
    ensure_eq!(seen, (0x11 + 3, 0x11 + 3), "page 3 through both mappings");
    let (size, _, runs) = fp_dirty(pager, v, 4)?;
    ensure_eq!(
        (size, runs.len()),
        (4 * FP_PAGE, 1),
        "one dirty run before the cut, and the header's size"
    );
    ensure_eq!(
        st(sys::vmo_set_content_size(v, FP_PAGE + 10)),
        Some(S::Ok),
        "the cut is allowed with a child and a mapping"
    );
    let (size, _, runs) = fp_dirty(pager, v, 4)?;
    ensure_eq!(size, FP_PAGE + 10, "the header's size is the new one");
    ensure!(
        runs.is_empty(),
        "the dirty page past the new end went with the rest"
    );
    fp_no_request(ch, "a cut asks the pager for nothing")?;
    // what is past the new end is no page of the file for the mapping, and what is inside it is as it was (a copy is a File: no `vmo_read` of it; its page 0 is read through its mapping, STR20)
    let mut b = [0u8; 4];
    ensure_eq!(
        st(sys::vmo_read(v, 0, b.as_mut_ptr(), 4)),
        Some(S::Ok),
        "the file below the cut"
    );
    ensure_eq!(b, [0x11u8; 4], "is as it was");
    // SAFETY: the copy's mapping is readable over its first page, which the pager supplied.
    let first = unsafe { core::ptr::read_volatile((PG_MAP + 8 * FP_PAGE) as *const u8) };
    ensure_eq!(first, 0x11, "and the copy's, through its mapping");
    ensure_eq!(st(sys::process_unmap(me, PG_MAP)), Some(S::Ok), "unmap");
    ensure_eq!(
        st(sys::process_unmap(me, PG_MAP + 8 * FP_PAGE)),
        Some(S::Ok),
        "unmap the child"
    );
    for h in [child, fv, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A cut and then a growth: the bytes the cut forgot read as zeros, in the page that held the end and in the pages the growth adds.
pub fn cut_then_grow_reads_zeros() -> Outcome {
    let (pager, ch, v) = file_pager(3 * FP_PAGE)?;
    for p in 0..3 {
        fp_supply(pager, v, p, 0x77)?;
    }
    let s = stream(v, ast::READ)?;
    ok(
        sys::vmo_set_content_size(v, FP_PAGE + 100),
        "cut inside page 1",
    )?;
    ok(sys::vmo_set_content_size(v, FP_PAGE + 3000), "grow again")?;
    let mut got = vec![0u8; 2900];
    let r = sys::stream_xfer(s, false, got.as_mut_ptr(), got.len(), FP_PAGE + 100);
    ensure_eq!(
        (r.status, r.a1 as usize),
        (0, got.len()),
        "read what the cut forgot"
    );
    ensure!(
        got.iter().all(|&b| b == 0),
        "the forgotten bytes read as zeros"
    );
    let mut head = [0u8; 100];
    let r = sys::stream_xfer(s, false, head.as_mut_ptr(), 100, FP_PAGE);
    ensure_eq!((r.status, r.a1), (0, 100), "read what stayed");
    ensure_eq!(head, [0x77u8; 100], "as it was");
    fp_no_request(ch, "nothing asked the pager: the pages are in memory")?;
    for h in [s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR16: a pager that keeps the old bytes of a file it was cut from (its store is never truncated) cannot show them after a regrowth: the pager answers 0x77 for every page and also supplies the
/// old range unasked after the regrowth. A stream read, `vmo_read`, a mapped load and `vmo_read_async` all see zeros, and the pager is asked for nothing above the cut.
pub fn a_pager_that_keeps_old_bytes_cannot_show_them_after_a_cut_and_regrowth() -> Outcome {
    let (pager, ch, v) = file_pager(4 * FP_PAGE)?;
    for p in 0..4 {
        fp_supply(pager, v, p, 0x77)?;
    }
    ok(
        sys::vmo_set_content_size(v, FP_PAGE + 100),
        "cut inside page 1",
    )?;
    ok(sys::vmo_set_content_size(v, 8 * FP_PAGE), "grow again")?;
    // the pager supplies the old range again, unasked: the kernel keeps what it zero-fills
    for p in 1..4 {
        fp_supply(pager, v, p, 0x77)?;
    }
    let from = FP_PAGE + 100;
    let n = (8 * FP_PAGE - from) as usize;
    // a stream
    let s = stream(v, ast::READ)?;
    let mut got = vec![0u8; n];
    let r = sys::stream_xfer(s, false, got.as_mut_ptr(), n, from);
    ensure_eq!((r.status, r.a1 as usize), (0, n), "the stream read");
    ensure!(got.iter().all(|&b| b == 0), "a stream read shows zeros");
    // vmo_read
    let mut got = vec![0xeeu8; n];
    let r = sys::vmo_read(v, from, got.as_mut_ptr(), n);
    ensure_eq!(r.status, 0, "vmo_read");
    ensure!(got.iter().all(|&b| b == 0), "vmo_read shows zeros");
    // a mapped load, a byte in every page past the cut
    let at = ok(
        sys::process_map_anywhere(me()?, v, 0, 8 * FP_PAGE, PF_R | MW),
        "map the file",
    )?
    .a1 as u64;
    for off in [
        FP_PAGE + 100,
        FP_PAGE + 4000,
        2 * FP_PAGE,
        3 * FP_PAGE + 5,
        5 * FP_PAGE,
        7 * FP_PAGE + 4095,
    ] {
        // SAFETY: the mapping is readable and 8 pages long; `off` is inside it.
        let b = unsafe { core::ptr::read_volatile((at + off) as *const u8) };
        ensure_eq!(b, 0, "a mapped load shows zeros");
    }
    // SAFETY: as above.
    ensure_eq!(
        unsafe { core::ptr::read_volatile((at + FP_PAGE + 99) as *const u8) },
        0x77,
        "what stayed"
    );
    ok(sys::process_unmap(me()?, at), "unmap")?;
    // vmo_read_async
    let started = rt::aread::Request::start(v, from, 3 * FP_PAGE, 0);
    ensure!(
        started.is_ok(),
        "vmo_read_async: {:?}",
        started.as_ref().err()
    );
    let Ok(mut req) = started else {
        return Ok(());
    };
    wait_signal(
        req.handle(),
        sig::READABLE,
        2000,
        "the read request completes",
    )?;
    let mut buf = vec![0xeeu8; 3 * FP_PAGE as usize];
    match req.result(&mut buf) {
        core::task::Poll::Ready(Ok(m)) => {
            ensure_eq!(m, buf.len(), "the request's bytes");
            ensure!(buf.iter().all(|&b| b == 0), "vmo_read_async shows zeros");
        }
        other => {
            ensure!(false, "the request's result: {:?}", other);
        }
    }
    drop(req);
    fp_no_request(ch, "nothing above the cut was asked of the pager")?;
    for h in [s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR16: a growth to a gibibyte is a hole: a read in the middle and at the last page is zeros with no request, and the VMO's committed pages stay 0 after the stream reads; a mapped load of
/// a hole page makes one page.
pub fn a_hole_of_a_gibibyte_reads_zeros_with_no_request() -> Outcome {
    let (pager, ch, v) = file_pager(FP_PAGE)?;
    fp_supply(pager, v, 0, 0x66)?;
    ok(sys::vmo_set_content_size(v, 1 << 30), "grow to a gibibyte")?;
    let s = stream(v, ast::READ)?;
    for off in [512u64 << 20, (1u64 << 30) - FP_PAGE] {
        let mut got = vec![0xeeu8; FP_PAGE as usize];
        let r = sys::stream_xfer(s, false, got.as_mut_ptr(), got.len(), off);
        ensure_eq!((r.status, r.a1 as usize), (0, got.len()), "read the hole");
        ensure!(got.iter().all(|&b| b == 0), "the hole is zeros");
    }
    fp_no_request(ch, "a hole is asked of nobody")?;
    ensure_eq!(
        vmo_info(v)?.committed_pages,
        1,
        "only the supplied page: the reads made nothing"
    );
    let at = ok(
        sys::process_map_anywhere(me()?, v, 512 << 20, FP_PAGE, PF_R | MW),
        "map a hole page",
    )?
    .a1 as u64;
    // SAFETY: the page was just mapped readable.
    ensure_eq!(
        unsafe { core::ptr::read_volatile(at as *const u8) },
        0,
        "a mapped load of the hole"
    );
    fp_no_request(ch, "the load asked nothing")?;
    ensure_eq!(vmo_info(v)?.committed_pages, 2, "the load made one page");
    ok(sys::process_unmap(me()?, at), "unmap")?;
    for h in [s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR16: a mapped store into a hole of a `WRITER_PAYS` file asks the server for the GRANT (never a READ), the storing job is charged one page and the server's job none, and
/// the charge goes back to the server's job at `pager_writeback_done`.
pub fn a_store_into_a_hole_waits_for_the_grant_and_the_writer_pays() -> Outcome {
    let root = root_job()?;
    let server = wp_job(root, 64)?;
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    let v = ok(
        sys::pager_create_vmo_in(
            pager,
            TD_KEY,
            TD_PAGE,
            rt::abi::vmo_flags::WRITER_PAYS,
            server,
        ),
        "a trapped file in the server's job",
    )?
    .a1 as u64;
    fp_supply(pager, v, 0, 0x11)?;
    ok(
        sys::vmo_set_content_size(v, 8 * TD_PAGE),
        "grow: pages 1.. are a hole",
    )?;
    let vw = view(v)?;
    let at = ok(
        sys::process_map_anywhere(me()?, vw, 0, 8 * TD_PAGE, PF_R | PF_W | MW),
        "map the view",
    )?
    .a1 as u64;
    let (s0, c0) = (wp_pages(server)?, vmo_info(v)?.committed_pages);
    TD_ADDR.store(at + 4 * TD_PAGE + 8, Ordering::SeqCst);
    TD_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(td_storer, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (TD_KEY, 4 * TD_PAGE, TD_PAGE, rt::abi::pager::GRANT),
        "a GRANT for the page, never a READ"
    );
    ensure!(!request_waiting(ch, 20), "no second request");
    ensure_eq!(TD_DONE.load(Ordering::SeqCst), 0, "the store waits");
    ensure_eq!(
        (wp_pages(server)?, vmo_info(v)?.committed_pages),
        (s0, c0),
        "nothing is made or charged to the server while it waits"
    );
    ok(
        sys::pager_grant(pager, v, 4 * TD_PAGE, TD_PAGE),
        "grant the page",
    )?;
    wait_signal(t, sig::TERMINATED, 2000, "the store goes through")?;
    sys::handle_close(t);
    ensure_eq!(
        (wp_pages(server)?, vmo_info(v)?.committed_pages),
        (s0, c0 + 1),
        "the page was made, and the storing job paid for it: the server's job did not"
    );
    ensure_eq!(
        fp_dirty(pager, v, 8)?.2,
        vec![(4 * TD_PAGE, TD_PAGE)],
        "the page is dirty and listed"
    );
    ok(
        sys::pager_writeback_begin(pager, v, 4 * TD_PAGE, TD_PAGE),
        "begin",
    )?;
    ok(
        sys::pager_writeback_done(pager, v, 4 * TD_PAGE, TD_PAGE),
        "done",
    )?;
    ensure_eq!(
        wp_pages(server)?,
        s0 + 1,
        "the charge went back to the server's job at the writeback"
    );
    fp_no_request(ch, "no other request")?;
    ok(sys::process_unmap(me()?, at), "unmap")?;
    wp_close(&[vw, v, pager, ch, server]);
    Ok(())
}

/// STR16: a page the pager wrote back above a hole is the pager's: after the server's decommit (the deterministic stand-in for a reclaim) a read of it asks for it again, once, and a read of
/// the hole beside it asks nothing.
pub fn a_written_back_page_above_a_hole_is_asked_for_again_after_a_decommit() -> Outcome {
    let (pager, ch, v) = file_pager(0)?;
    ok(sys::vmo_set_content_size(v, 8 * FP_PAGE), "grow: all hole")?;
    let ws = stream(v, ast::WRITE)?;
    let data = [0x44u8; 16];
    let r = sys::stream_xfer(ws, true, data.as_ptr() as *mut u8, data.len(), 5 * FP_PAGE);
    ensure_eq!(
        (r.status, r.a1),
        (0, 16),
        "a write into the hole: no wait for the pager"
    );
    fp_no_request(ch, "the write asked nothing")?;
    ensure_eq!(
        fp_dirty(pager, v, 8)?.2,
        vec![(5 * FP_PAGE, FP_PAGE)],
        "page 5 is dirty"
    );
    ok(
        sys::pager_writeback_begin(pager, v, 5 * FP_PAGE, FP_PAGE),
        "begin",
    )?;
    ok(
        sys::pager_writeback_done(pager, v, 5 * FP_PAGE, FP_PAGE),
        "done",
    )?;
    ok(
        sys::vmo_decommit(v, 5 * FP_PAGE, FP_PAGE),
        "the server's decommit",
    )?;
    // the page above (6) and the one below (4) are holes: read with no request
    let mut buf = vec![0xeeu8; FP_PAGE as usize];
    let r = sys::vmo_read(v, 6 * FP_PAGE, buf.as_mut_ptr(), buf.len());
    ensure_eq!(r.status, 0, "read the hole");
    ensure!(buf.iter().all(|&b| b == 0), "zeros");
    fp_no_request(ch, "a hole is asked of nobody")?;
    // the written-back page is the pager's: one READ for it
    FP_V.store(v, Ordering::SeqCst);
    FP_OFF.store(5 * FP_PAGE, Ordering::SeqCst);
    FP_LEN.store(16, Ordering::SeqCst);
    FP_BUF.store(buf_map(16, 0xee)? as u64, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    FP_STATUS.store(1, Ordering::SeqCst);
    let t = new_thread(fp_reader, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (FP_KEY, 5 * FP_PAGE, FP_PAGE, rt::abi::pager::READ),
        "one READ, for the written-back page"
    );
    fp_supply(pager, v, 5, 0x44)?;
    wait_signal(t, sig::TERMINATED, 2000, "the reader ends")?;
    sys::handle_close(t);
    ensure_eq!(FP_STATUS.load(Ordering::SeqCst), 0, "the read");
    fp_no_request(ch, "and no other")?;
    for h in [ws, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR16: the server's own write into a hole of its file never waits for the pager (which is the server itself): one thread writes, no request comes, and the write is done.
pub fn the_servers_own_write_into_a_hole_never_waits_for_itself() -> Outcome {
    let (pager, ch, v) = file_pager(FP_PAGE)?;
    ok(
        sys::vmo_set_content_size(v, 16 * FP_PAGE),
        "grow: pages 1.. are a hole",
    )?;
    let ws = stream(v, ast::WRITE)?;
    FP_S.store(ws, Ordering::SeqCst);
    FP_OFF.store(9 * FP_PAGE + 100, Ordering::SeqCst);
    FP_LEN.store(32, Ordering::SeqCst);
    FP_BUF.store(buf_map(32, 0x6b)? as u64, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(fp_writer, 0)?;
    wait_signal(
        t,
        sig::TERMINATED,
        2000,
        "the write ends: it waited for no one",
    )?;
    sys::handle_close(t);
    ensure_eq!(
        (
            FP_STATUS.load(Ordering::SeqCst),
            FP_COUNT.load(Ordering::SeqCst)
        ),
        (0, 32),
        "the write"
    );
    fp_no_request(ch, "no request")?;
    let rs = stream(v, ast::READ)?;
    let mut got = [0u8; 32];
    let r = sys::stream_xfer(rs, false, got.as_mut_ptr(), 32, 9 * FP_PAGE + 100);
    ensure_eq!((r.status, r.a1), (0, 32), "read it back");
    ensure_eq!(got, [0x6bu8; 32], "as written");
    for h in [rs, ws, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR16: the server decommits its tail page (the content ends inside it), then writes past the end with a gap through its own stream: no request, no wait, and the tail's old bytes past the old
/// end read as zeros once the pager supplies the page below the old end.
pub fn the_servers_own_pwrite_past_the_end_with_a_reclaimed_tail_never_waits() -> Outcome {
    let (pager, ch, v) = file_pager(FP_PAGE + 1000)?;
    fp_supply(pager, v, 1, 0x55)?;
    ok(
        sys::vmo_decommit(v, FP_PAGE, FP_PAGE),
        "the server's decommit of the tail page",
    )?;
    let ws = stream(v, ast::WRITE)?;
    FP_S.store(ws, Ordering::SeqCst);
    FP_OFF.store(6 * FP_PAGE + 3, Ordering::SeqCst);
    FP_LEN.store(8, Ordering::SeqCst);
    FP_BUF.store(buf_map(8, 0x31)? as u64, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(fp_writer, 0)?;
    wait_signal(
        t,
        sig::TERMINATED,
        2000,
        "the write ends: it waited for no one",
    )?;
    sys::handle_close(t);
    ensure_eq!(
        (
            FP_STATUS.load(Ordering::SeqCst),
            FP_COUNT.load(Ordering::SeqCst)
        ),
        (0, 8),
        "the write"
    );
    fp_no_request(ch, "no request for the tail, the gap or the write")?;
    // the tail page below the old end is the pager's: asked for when read, and zeroed past the old end
    FP_V.store(v, Ordering::SeqCst);
    FP_OFF.store(FP_PAGE, Ordering::SeqCst);
    FP_LEN.store(FP_PAGE, Ordering::SeqCst);
    FP_BUF.store(buf_map(FP_PAGE, 0xee)? as u64, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    FP_STATUS.store(1, Ordering::SeqCst);
    let t = new_thread(fp_reader, 0)?;
    let (_, off, _, kind) = pager_request(ch)?;
    ensure_eq!(
        (off, kind),
        (FP_PAGE, rt::abi::pager::READ),
        "the tail page is asked for by the read"
    );
    fp_supply(pager, v, 1, 0x55)?;
    wait_signal(t, sig::TERMINATED, 2000, "the reader ends")?;
    sys::handle_close(t);
    ensure_eq!(FP_STATUS.load(Ordering::SeqCst), 0, "the read");
    // SAFETY: the buffer is `FP_PAGE` bytes `buf_map` made and the reader has ended.
    let got = unsafe {
        core::slice::from_raw_parts(FP_BUF.load(Ordering::SeqCst) as *const u8, FP_PAGE as usize)
    };
    ensure!(
        got[..1000].iter().all(|&b| b == 0x55),
        "below the old end: the pager's"
    );
    ensure!(
        got[1000..].iter().all(|&b| b == 0),
        "past the old end: zeros"
    );
    for h in [ws, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A kernel copy waiting for a page the pager owes ends when a cut puts the page past the end of the file: INVALID_ARGS, and the pager is never asked again for it.
pub fn a_reader_waiting_for_a_page_that_is_cut_ends() -> Outcome {
    let (pager, ch, v) = file_pager(8 * FP_PAGE)?;
    FP_V.store(v, Ordering::SeqCst);
    FP_OFF.store(6 * FP_PAGE, Ordering::SeqCst);
    FP_LEN.store(8, Ordering::SeqCst);
    FP_BUF.store(buf_map(8, 0)? as u64, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    FP_STATUS.store(0, Ordering::SeqCst);
    let t = new_thread(fp_reader, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (FP_KEY, 6 * FP_PAGE, FP_PAGE, rt::abi::pager::READ),
        "the reader asks for page 6"
    );
    ensure_eq!(FP_DONE.load(Ordering::SeqCst), 0, "and waits");
    ok(sys::vmo_set_content_size(v, 3 * FP_PAGE), "cut below it")?;
    wait_signal(t, sig::TERMINATED, 2000, "the reader ends")?;
    sys::handle_close(t);
    ensure_eq!(
        FP_STATUS.load(Ordering::SeqCst),
        S::InvalidArgs.code() as i64 as u64,
        "its copy ends INVALID_ARGS"
    );
    fp_no_request(ch, "no second request for a page past the end")?;
    for h in [v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

// ---- STR4: the dirty trap (every file a pager makes): a page goes dirty only with the server's grant.

const TD_KEY: u64 = 0x44;
const TD_PAGE: u64 = 4096;
const TD_MAP: u64 = 0x5d4_0000;

static TD_ADDR: AtomicU64 = AtomicU64::new(0);
static TD_DONE: AtomicU32 = AtomicU32::new(0);
static TD_CH: AtomicU64 = AtomicU64::new(0);
static TD_STATUS: AtomicU64 = AtomicU64::new(0);

/// A trapped file of 4 pages, every page supplied (clean): (pager, request channel, the server's own VMO).
fn trap_file() -> Result<(u64, u64, u64), Detail> {
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    let v = ok(
        sys::pager_create_vmo(pager, TD_KEY, 4 * TD_PAGE, 0),
        "pager_create_vmo",
    )?
    .a1 as u64;
    for p in 0..4 {
        fp_supply(pager, v, p, 0x11)?;
    }
    Ok((pager, ch, v))
}

/// A thread that stores one byte at `TD_ADDR`.
extern "C" fn td_storer(_: usize) -> ! {
    // SAFETY: the address is a page of a mapping the test made read-write and keeps until the thread has ended.
    unsafe { core::ptr::write_volatile(TD_ADDR.load(Ordering::SeqCst) as *mut u8, 0x5a) };
    TD_DONE.store(1, Ordering::SeqCst);
    sys::thread_exit(0)
}

/// A thread that reads one message of channel `TD_CH` into the memory at `TD_ADDR` (a page of a mapped trapped file).
extern "C" fn td_reader(_: usize) -> ! {
    let r = sys::channel_read(
        TD_CH.load(Ordering::SeqCst),
        TD_ADDR.load(Ordering::SeqCst) as *mut u8,
        16,
        core::ptr::null_mut(),
        0,
    );
    TD_STATUS.store(r.status as i64 as u64, Ordering::SeqCst);
    TD_DONE.store(1, Ordering::SeqCst);
    sys::thread_exit(0)
}

/// A store through a mapping of a clean page of a trapped file asks the server for the grant and sleeps; the grant lets it through, spends itself, and the page is listed dirty. A second store to
/// the page (dirty) asks for nothing.
pub fn a_store_to_a_clean_page_waits_for_the_servers_grant() -> Outcome {
    let me = me()?;
    let (pager, ch, v) = trap_file()?;
    let vw = view(v)?;
    ensure_eq!(
        st(sys::process_map(
            me,
            vw,
            TD_MAP,
            0,
            4 * TD_PAGE,
            PF_R | PF_W | MW
        )),
        Some(S::Ok),
        "map the view"
    );
    // (a load needs no grant: the pages are there)
    // SAFETY: the mapping is read-write and 4 pages long.
    let first = unsafe { core::ptr::read_volatile(TD_MAP as *const u8) };
    ensure_eq!(first, 0x11, "a load of a clean page asks nothing");
    fp_no_request(ch, "a load")?;
    TD_ADDR.store(TD_MAP + TD_PAGE + 8, Ordering::SeqCst);
    TD_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(td_storer, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (TD_KEY, TD_PAGE, TD_PAGE, rt::abi::pager::GRANT),
        "one GRANT request, for the page"
    );
    ensure!(!request_waiting(ch, 20), "no second request while it waits");
    ensure_eq!(TD_DONE.load(Ordering::SeqCst), 0, "the store waits");
    ensure_eq!(fp_dirty(pager, v, 4)?.2.len(), 0, "and the page is clean");
    let r = ok(
        sys::pager_grant(pager, v, TD_PAGE, TD_PAGE),
        "grant the page",
    )?;
    ensure_eq!(r.a1 as u64, TD_PAGE, "the bytes granted");
    wait_signal(t, sig::TERMINATED, 2000, "the store goes through")?;
    sys::handle_close(t);
    ensure_eq!(
        fp_dirty(pager, v, 4)?.2,
        vec![(TD_PAGE, TD_PAGE)],
        "page 1 is dirty, and only it"
    );
    // (the grant was spent: a second store, to the dirty page, needs none; one to another page asks again)
    TD_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(td_storer, 0)?;
    wait_signal(t, sig::TERMINATED, 2000, "a store to a dirty page")?;
    sys::handle_close(t);
    fp_no_request(ch, "a store to a dirty page")?;
    TD_ADDR.store(TD_MAP + 2 * TD_PAGE, Ordering::SeqCst);
    let t = new_thread(td_storer, 0)?;
    let (_, off, _, kind) = pager_request(ch)?;
    ensure_eq!(
        (off, kind),
        (2 * TD_PAGE, rt::abi::pager::GRANT),
        "another page needs its own grant"
    );
    ok(
        sys::pager_grant(pager, v, 2 * TD_PAGE, TD_PAGE),
        "grant page 2",
    )?;
    wait_signal(t, sig::TERMINATED, 2000, "the second store goes through")?;
    sys::handle_close(t);
    ensure_eq!(
        st(sys::process_unmap_range(me, TD_MAP, 4 * TD_PAGE)),
        Some(S::Ok),
        "unmap"
    );
    for h in [vw, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// The server refuses the grant a mapped store waits for: the store takes a PAGER exception with the status as its cause, and the handler's RETRY after a grant lets it through.
pub fn a_refused_grant_faults_a_mapped_store() -> Outcome {
    let me = me()?;
    let (pager, ch, v) = trap_file()?;
    let vw = view(v)?;
    ensure_eq!(
        st(sys::process_map(
            me,
            vw,
            TD_MAP,
            0,
            4 * TD_PAGE,
            PF_R | PF_W | MW
        )),
        Some(S::Ok),
        "map the view"
    );
    let ech = ok(sys::process_exception_channel(me), "the channel")?.a1 as u64;
    TD_ADDR.store(TD_MAP + 3 * TD_PAGE, Ordering::SeqCst);
    TD_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(td_storer, 0)?;
    let (_, off, _, kind) = pager_request(ch)?;
    ensure_eq!(
        (off, kind),
        (3 * TD_PAGE, rt::abi::pager::GRANT),
        "the request"
    );
    ensure_eq!(
        st(sys::pager_fail_grant(
            pager,
            v,
            3 * TD_PAGE,
            TD_PAGE,
            S::PeerClosed as i32
        )),
        Some(S::Ok),
        "refuse the grant"
    );
    let (kind, _tid, _pc, addr, cause, th, eh) = ex2_message(ech)?;
    ensure_eq!(
        kind,
        u64::from(rt::abi::arch::fault::PAGER),
        "a PAGER fault"
    );
    ensure_eq!(addr, TD_MAP + 3 * TD_PAGE, "at the page");
    ensure_eq!(
        cause,
        S::PeerClosed.code() as i64 as u64,
        "with the server's status as the cause"
    );
    ensure_eq!(fp_dirty(pager, v, 4)?.2.len(), 0, "the page stayed clean");
    // the handler grants after all and retries
    ok(
        sys::pager_grant(pager, v, 3 * TD_PAGE, TD_PAGE),
        "grant it after all",
    )?;
    ensure_eq!(
        st(sys::exception_resume(eh, rt::abi::exception::RETRY)),
        Some(S::Ok),
        "RETRY"
    );
    wait_signal(t, sig::TERMINATED, 2000, "the store goes through")?;
    sys::handle_close(t);
    ensure_eq!(
        fp_dirty(pager, v, 4)?.2,
        vec![(3 * TD_PAGE, TD_PAGE)],
        "now it is dirty"
    );
    for h in [eh, th, ech, vw, v, pager, ch] {
        sys::handle_close(h);
    }
    sys::process_unmap_range(me, TD_MAP, 4 * TD_PAGE);
    Ok(())
}

/// A stream write through a File of a trapped file waits for the grant; a refusal ends it with the server's status, nothing moved.
pub fn a_refused_grant_is_no_space_at_the_write() -> Outcome {
    let (pager, ch, v) = trap_file()?;
    let vw = view(v)?;
    let s = stream(vw, ast::WRITE)?;
    FP_OFF.store(TD_PAGE, Ordering::SeqCst);
    FP_S.store(s, Ordering::SeqCst);
    FP_BUF.store(buf_map(100, 0x5a)? as u64, Ordering::SeqCst);
    FP_LEN.store(100, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(fp_writer, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (TD_KEY, TD_PAGE, TD_PAGE, rt::abi::pager::GRANT),
        "one GRANT request"
    );
    ensure_eq!(FP_DONE.load(Ordering::SeqCst), 0, "the writer waits");
    ensure_eq!(fp_dirty(pager, v, 4)?.2.len(), 0, "and has written nothing");
    ok(
        sys::pager_fail_grant(pager, v, TD_PAGE, TD_PAGE, S::Quota as i32),
        "refuse the grant",
    )?;
    wait_signal(t, sig::TERMINATED, 2000, "the writer ends")?;
    sys::handle_close(t);
    ensure_eq!(
        FP_STATUS.load(Ordering::SeqCst),
        S::Quota.code() as i64 as u64,
        "the server's status (a1 is no count on an error)"
    );
    ensure_eq!(
        FP_A2.load(Ordering::SeqCst),
        0,
        "a QUOTA the server gave names a2 as 0, not the caller's own argument register (the record's size, 32)"
    );
    ensure_eq!(fp_dirty(pager, v, 4)?.2.len(), 0, "the page stayed clean");
    // a grant ahead lets the next write through with no request
    ok(sys::pager_grant(pager, v, TD_PAGE, TD_PAGE), "grant ahead")?;
    FP_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(fp_writer, 0)?;
    wait_signal(t, sig::TERMINATED, 2000, "the write goes through")?;
    sys::handle_close(t);
    ensure_eq!(
        (
            FP_STATUS.load(Ordering::SeqCst),
            FP_COUNT.load(Ordering::SeqCst)
        ),
        (0, 100),
        "the whole write"
    );
    fp_no_request(ch, "a write inside a grant")?;
    ensure_eq!(fp_dirty(pager, v, 4)?.2, vec![(TD_PAGE, TD_PAGE)], "dirty");
    for h in [s, vw, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// The server writes its own file (through the handle `pager_create_vmo` returned: `vmo_write`, and a stream over it) with no grant at all, and nothing is asked of it.
pub fn a_server_writing_its_own_file_never_waits() -> Outcome {
    let (pager, ch, v) = trap_file()?;
    ok(sys::vmo_write(v, 0, [7u8; 16].as_ptr(), 16), "vmo_write")?;
    let s = stream(v, ast::WRITE)?;
    FP_OFF.store(TD_PAGE, Ordering::SeqCst);
    FP_S.store(s, Ordering::SeqCst);
    FP_BUF.store(buf_map(100, 0x5a)? as u64, Ordering::SeqCst);
    FP_LEN.store(100, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(fp_writer, 0)?;
    wait_signal(t, sig::TERMINATED, 2000, "the stream write does not wait")?;
    sys::handle_close(t);
    ensure_eq!(
        (
            FP_STATUS.load(Ordering::SeqCst),
            FP_COUNT.load(Ordering::SeqCst)
        ),
        (0, 100),
        "the whole write"
    );
    fp_no_request(ch, "the server's own writes")?;
    ensure_eq!(
        fp_dirty(pager, v, 4)?.2,
        vec![(0, 2 * TD_PAGE)],
        "pages 0 and 1 are dirty, with no grant asked or given"
    );
    let vw = view(v)?;
    for h in [s, vw, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A call whose out-buffer is a page of a mapped trapped file (`channel_read` into it) waits for the grant **before** it has effects (OD161: peek, copy, commit): while it waits the message is still in
/// the channel; after the grant the call completes, the message is gone and its bytes are in the file.
pub fn a_system_call_writing_into_a_mapped_file_waits_before_it_has_effects() -> Outcome {
    let me = me()?;
    let (pager, ch, v) = trap_file()?;
    let vw = view(v)?;
    ensure_eq!(
        st(sys::process_map(
            me,
            vw,
            TD_MAP,
            0,
            4 * TD_PAGE,
            PF_R | PF_W | MW
        )),
        Some(S::Ok),
        "map the view"
    );
    let c = ok(sys::channel_create(), "channel_create")?;
    let (a, b) = (c.a1 as u64, c.a2 as u64);
    ok(
        sys::channel_write(a, b"hello".as_ptr(), 5, core::ptr::null(), 0),
        "channel_write",
    )?;
    TD_CH.store(b, Ordering::SeqCst);
    TD_ADDR.store(TD_MAP + 2 * TD_PAGE + 16, Ordering::SeqCst);
    TD_DONE.store(0, Ordering::SeqCst);
    TD_STATUS.store(0, Ordering::SeqCst);
    let t = new_thread(td_reader, 0)?;
    let (_, off, _, kind) = pager_request(ch)?;
    ensure_eq!(
        (off, kind),
        (2 * TD_PAGE, rt::abi::pager::GRANT),
        "the call's copy asks for the grant of the page it writes"
    );
    ensure_eq!(TD_DONE.load(Ordering::SeqCst), 0, "the call waits");
    ensure!(
        sys::object_signals(b).a1 as u32 & sig::READABLE != 0,
        "and the message is still in the channel: the call has had no effect"
    );
    ok(
        sys::pager_grant(pager, v, 2 * TD_PAGE, TD_PAGE),
        "grant the page",
    )?;
    wait_signal(t, sig::TERMINATED, 2000, "the call completes")?;
    sys::handle_close(t);
    ensure_eq!(TD_STATUS.load(Ordering::SeqCst), 0, "OK");
    ensure!(
        sys::object_signals(b).a1 as u32 & sig::READABLE == 0,
        "the message was taken"
    );
    // SAFETY: the mapping is 4 pages and the call wrote 5 bytes at the address.
    let got = unsafe { core::slice::from_raw_parts((TD_MAP + 2 * TD_PAGE + 16) as *const u8, 5) };
    ensure_eq!(got, b"hello", "and its bytes are in the file");
    ensure_eq!(
        fp_dirty(pager, v, 4)?.2,
        vec![(2 * TD_PAGE, TD_PAGE)],
        "dirty"
    );
    sys::process_unmap_range(me, TD_MAP, 4 * TD_PAGE);
    for h in [a, b, vw, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// `pager_writeback_fail`: a writer to a page in transit waits for a new grant; the failed writeback makes the page dirty again, the writer looks again and needs none, and the next query lists the page. The
/// call's arguments, and `pager_revoke`'s length of a trapped file.
pub fn a_failed_writeback_leaves_the_page_dirty_and_ends_the_grant_wait() -> Outcome {
    let (pager, ch, v) = trap_file()?;
    ok(sys::vmo_write(v, 0, [7u8; 16].as_ptr(), 16), "dirty page 0")?;
    let vw = view(v)?;
    let s = stream(vw, ast::WRITE)?;
    GR_STREAM.store(s, Ordering::SeqCst);
    GR_BUF.store(buf_map(100, 0x5a)? as u64, Ordering::SeqCst);
    GR_LEN.store(100, Ordering::SeqCst);
    GR_DONE.store(0, Ordering::SeqCst);
    let r = ok(
        sys::pager_writeback_begin(pager, v, 0, 4 * TD_PAGE),
        "begin",
    )?;
    ensure_eq!(r.a1, 1, "one page in transit");
    ensure_eq!(
        fp_dirty(pager, v, 4)?.2.len(),
        0,
        "a page in transit is not listed"
    );
    let t = new_thread(grant_writer, 0)?;
    // (the server's own write dirtied page 0, so a WRITEBACK notice (a hint the memory worker sends once, when it runs) may come before the GRANT request: the design fixes no order
    // between the two, only that each is sent; the test waits for the GRANT)
    let (mut key, mut off, mut len, mut kind) = pager_request(ch)?;
    while kind == rt::abi::pager::WRITEBACK {
        (key, off, len, kind) = pager_request(ch)?;
    }
    ensure_eq!(
        (key, off, len, kind),
        (TD_KEY, 0, TD_PAGE, rt::abi::pager::GRANT),
        "a store in transit asks for a new grant"
    );
    ensure_eq!(GR_DONE.load(Ordering::SeqCst), 0, "the writer waits");
    // the arguments
    ensure_eq!(
        st(sys::pager_writeback_fail(0xdead_beef, v, 0, TD_PAGE)),
        Some(S::BadHandle),
        "a stale pager"
    );
    ensure_eq!(
        st(sys::pager_writeback_fail(v, v, 0, TD_PAGE)),
        Some(S::WrongType),
        "a VMO is no pager"
    );
    let other = ok(sys::pager_create(), "a second pager")?;
    ensure_eq!(
        st(sys::pager_writeback_fail(other.a1 as u64, v, 0, TD_PAGE)),
        Some(S::AccessDenied),
        "another pager's file"
    );
    sys::handle_close(other.a1 as u64);
    sys::handle_close(other.a2 as u64);
    ensure_eq!(
        st(sys::pager_writeback_fail(pager, v, 1, TD_PAGE)),
        Some(S::InvalidArgs),
        "an offset that is not a page's"
    );
    ensure_eq!(
        st(sys::pager_writeback_fail(
            pager,
            v,
            0,
            (rt::abi::limits::MAX_PAGER_RANGE_PAGES + 1) * TD_PAGE
        )),
        Some(S::TooBig),
        "more than a range call allows"
    );
    ensure_eq!(
        st(sys::pager_revoke(
            pager,
            v,
            0,
            (rt::abi::limits::MAX_PAGER_RANGE_PAGES + 1) * TD_PAGE
        )),
        Some(S::TooBig),
        "the revoke of a trapped file reads its length"
    );
    ensure_eq!(GR_DONE.load(Ordering::SeqCst), 0, "still waiting");
    let r = ok(
        sys::pager_writeback_fail(pager, v, 0, 4 * TD_PAGE),
        "the writeback failed",
    )?;
    ensure_eq!(r.a1, 1, "one page is dirty again");
    wait_signal(
        t,
        sig::TERMINATED,
        2000,
        "the writer looks again and goes through",
    )?;
    sys::handle_close(t);
    ensure_eq!(
        (
            GR_STATUS.load(Ordering::SeqCst),
            GR_COUNT.load(Ordering::SeqCst)
        ),
        (0, 100),
        "the whole write"
    );
    fp_no_request(ch, "the writer after the failed writeback")?;
    ensure_eq!(
        fp_dirty(pager, v, 4)?.2,
        vec![(0, TD_PAGE)],
        "the page is dirty and listed"
    );
    for h in [s, vw, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A PI lock word is written by the kernel where nothing may wait, so a shared one in a file whose dirtying needs the server's grant is refused: NOT_SUPPORTED, nothing changed, no request sent.
pub fn a_pi_lock_on_a_shared_word_in_a_trapped_file_is_not_supported() -> Outcome {
    let me = me()?;
    let (pager, ch, v) = trap_file()?;
    let vw = view(v)?;
    ensure_eq!(
        st(sys::process_map(
            me,
            vw,
            TD_MAP,
            0,
            4 * TD_PAGE,
            PF_R | PF_W | MW
        )),
        Some(S::Ok),
        "map the view"
    );
    let word = (TD_MAP + TD_PAGE + 64) as *const u64;
    ensure_eq!(
        st(sys::futex_lock_pi_flags(
            word,
            sys::clock_get() + 100,
            rt::abi::futex_flags::SHARED
        )),
        Some(S::NotSupported),
        "a shared PI lock in a trapped file"
    );
    fp_no_request(ch, "the refused lock")?;
    ensure_eq!(fp_dirty(pager, v, 4)?.2.len(), 0, "nothing was written");
    sys::process_unmap_range(me, TD_MAP, 4 * TD_PAGE);
    for h in [vw, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// One `pager_grant` of many pages is one call (the kernel runs it a leaf at a time and answers the sum); the writes it allows send no request, and the revoke answers the bytes still unspent. A range of
/// more than `MAX_PAGER_RANGE_PAGES` is TOO_BIG.
pub fn a_grant_ahead_of_many_pages_is_one_call_and_lets_writes_through() -> Outcome {
    let (pager, ch, v) = trap_file()?;
    let vw = view(v)?;
    let pages = 300u64;
    let r = ok(
        sys::pager_grant(pager, v, 0, pages * TD_PAGE),
        "grant 300 pages",
    )?;
    ensure_eq!(
        r.a1 as u64,
        pages * TD_PAGE,
        "the bytes granted, over five leaves"
    );
    ensure_eq!(
        st(sys::pager_grant(
            pager,
            v,
            0,
            (rt::abi::limits::MAX_PAGER_RANGE_PAGES + 1) * TD_PAGE
        )),
        Some(S::TooBig),
        "more than a range call allows"
    );
    // a write over the four pages the file holds goes through with no request
    let s = stream(vw, ast::WRITE)?;
    FP_S.store(s, Ordering::SeqCst);
    FP_BUF.store(buf_map(4 * TD_PAGE, 0x5a)? as u64, Ordering::SeqCst);
    FP_LEN.store(4 * TD_PAGE, Ordering::SeqCst);
    FP_OFF.store(0, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(fp_writer, 0)?;
    wait_signal(t, sig::TERMINATED, 2000, "the write goes through")?;
    sys::handle_close(t);
    ensure_eq!(
        (
            FP_STATUS.load(Ordering::SeqCst),
            FP_COUNT.load(Ordering::SeqCst)
        ),
        (0, 4 * TD_PAGE),
        "the whole write"
    );
    fp_no_request(ch, "a write inside the grant")?;
    let r = ok(
        sys::pager_revoke(pager, v, 0, pages * TD_PAGE),
        "revoke the rest",
    )?;
    ensure_eq!(
        r.a1 as u64,
        (pages - 4) * TD_PAGE,
        "the bytes of grant the four pages did not spend"
    );
    for h in [s, vw, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

// ---- STR5: the writer pays. A writer is a child of crash role 87 in a job of its own: it `vmo_write`s one byte into the file it was handed, and answers the call's status.

const WP_KEY: u64 = 0x55;

/// Limits of a job with `pages` pages and no other limit (kernel bytes unlimited too: the payer's block is its kernel bytes).
fn wp_job(parent: u64, pages: u64) -> Result<u64, Detail> {
    job_kb(parent, u64::MAX, u64::MAX, pages, u64::MAX)
}

/// A job's usage of pages, once the dying VMOs' drains are done.
fn wp_pages(j: u64) -> Result<u64, Detail> {
    Ok(job_use(j, R::Pages)?.0)
}

/// Set a job's page limit, the rest of its limits open.
fn wp_limit(j: u64, pages: u64) -> Outcome {
    let mut l = OPEN_LIMITS;
    l[2] = pages;
    l[6] = u64::MAX;
    ensure_eq!(
        st(rt::sys::job_set_limits_with(j, &rt::sys::JobLimits::new(l))),
        Some(S::Ok),
        "set the page limit"
    );
    Ok(())
}

/// A file of one page charged to `server`, supplied (clean), with its pager: (pager, request channel, VMO).
fn wp_file(server: u64) -> Result<(u64, u64, u64), Detail> {
    wp_file_with(server, rt::abi::vmo_flags::WRITER_PAYS)
}

/// `wp_file` of a VMO made with `flags`.
fn wp_file_with(server: u64, flags: u64) -> Result<(u64, u64, u64), Detail> {
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    let v = ok(
        sys::pager_create_vmo_in(pager, WP_KEY, FP_PAGE, flags, server),
        "pager_create_vmo in the server's job",
    )?
    .a1 as u64;
    fp_supply(pager, v, 0, 0x22)?;
    Ok((pager, ch, v))
}

/// A writer in job `j`, ready.
fn wp_writer(j: u64) -> Result<(u64, u64), Detail> {
    let (p, mine) = launch_image_in(IMAGE.load(Ordering::Relaxed), 87, j)?;
    child_ready(p, mine)?;
    Ok((p, mine))
}

/// The writer writes one byte into `v`: the server hands it a WRITE stream made from its own handle (STR22: a pager's VMO cannot be sent, and the server's own side asks no grant), and it
/// writes with `stream_writev` at offset 0: the status of its write.
fn wp_write(mine: u64, v: u64) -> Result<i32, Detail> {
    let s = stream(v, ast::WRITE)?;
    ensure_eq!(
        sys::channel_write(mine, b"s".as_ptr(), 1, &s, 1).status,
        0,
        "ask the writer"
    );
    policy_child_answer(mine, "the writer's answer")
}

/// The server writes the page back: `pager_writeback_begin` and `pager_writeback_done` over the file's one page: (pages made clean, pages unpaid).
fn wp_writeback(pager: u64, v: u64) -> Result<(u64, u64), Detail> {
    ok(
        sys::pager_writeback_begin(pager, v, 0, FP_PAGE),
        "begin the writeback",
    )?;
    let r = ok(
        sys::pager_writeback_done(pager, v, 0, FP_PAGE),
        "end the writeback",
    )?;
    Ok((r.a1 as u64, r.a2 as u64))
}

fn wp_close(hs: &[u64]) {
    for &h in hs {
        sys::handle_close(h);
    }
}

/// A job that writes into a clean page of a file pays for it, from the server's job (the page it dirtied is its own until it is written back): the writer's pages go up by one, the server's down by one.
pub fn a_writer_pays_for_the_pages_it_dirties() -> Outcome {
    let root = root_job()?;
    let (server, writer) = (wp_job(root, 64)?, wp_job(root, 256)?);
    let (pager, ch, v) = wp_file(server)?;
    let (p, mine) = wp_writer(writer)?;
    let (s0, w0) = (wp_pages(server)?, wp_pages(writer)?);
    ensure_eq!(s0, 1, "the server's job holds the supplied page");
    ensure_eq!(wp_write(mine, v)?, 0, "the write");
    ensure_eq!(
        (wp_pages(server)?, wp_pages(writer)?),
        (s0 - 1, w0 + 1),
        "the page moved to the writer"
    );
    ensure_eq!(fp_dirty(pager, v, 1)?.2, vec![(0, FP_PAGE)], "and is dirty");
    let _ = ch;
    ok(sys::process_kill(p, 3), "end the writer")?;
    wait_ended(p, 3000)?;
    wp_close(&[p, mine, v, pager, ch, server, writer]);
    Ok(())
}

/// A file made without WRITER_PAYS (every file before ABI 27.7) is paid for by the server's job whoever writes: the writer's pages do not move, and a writer with no room is not refused.
pub fn a_file_without_writer_pays_stays_the_servers_to_pay() -> Outcome {
    let root = root_job()?;
    let (server, writer) = (wp_job(root, 64)?, wp_job(root, 256)?);
    let (pager, ch, v) = wp_file_with(server, 0)?;
    let (p, mine) = wp_writer(writer)?;
    let (s0, w0) = (wp_pages(server)?, wp_pages(writer)?);
    ensure_eq!(wp_write(mine, v)?, 0, "the write");
    ensure_eq!(
        (wp_pages(server)?, wp_pages(writer)?),
        (s0, w0),
        "the page stayed the server's"
    );
    ok(sys::process_kill(p, 3), "end the writer")?;
    wait_ended(p, 3000)?;
    wp_close(&[p, mine, v, pager, ch, server, writer]);
    Ok(())
}

/// The second writer of a page that is dirty already pays nothing, and the first still pays.
pub fn a_second_writer_of_a_dirty_page_pays_nothing() -> Outcome {
    let root = root_job()?;
    let (server, w1, w2) = (wp_job(root, 64)?, wp_job(root, 256)?, wp_job(root, 256)?);
    let (pager, ch, v) = wp_file(server)?;
    let (p1, m1) = wp_writer(w1)?;
    let (p2, m2) = wp_writer(w2)?;
    let (a0, b0) = (wp_pages(w1)?, wp_pages(w2)?);
    ensure_eq!(wp_write(m1, v)?, 0, "the first writer");
    ensure_eq!(wp_write(m2, v)?, 0, "the second writer");
    ensure_eq!(
        (wp_pages(w1)?, wp_pages(w2)?, wp_pages(server)?),
        (a0 + 1, b0, 0),
        "the first dirtier pays, the second pays nothing"
    );
    for p in [p1, p2] {
        ok(sys::process_kill(p, 3), "end a writer")?;
        wait_ended(p, 3000)?;
    }
    wp_close(&[p1, m1, p2, m2, v, pager, ch, server, w1, w2]);
    Ok(())
}

/// A page written back is clean and the server's job pays for it again: `pager_writeback_done` answers one clean and none unpaid, and the writer's usage is what it was.
pub fn a_clean_page_is_the_servers_again() -> Outcome {
    let root = root_job()?;
    let (server, writer) = (wp_job(root, 64)?, wp_job(root, 256)?);
    let (pager, ch, v) = wp_file(server)?;
    let (p, mine) = wp_writer(writer)?;
    let w0 = wp_pages(writer)?;
    ensure_eq!(wp_write(mine, v)?, 0, "the write");
    ensure_eq!(wp_pages(writer)?, w0 + 1, "the writer pays");
    ensure_eq!(wp_writeback(pager, v)?, (1, 0), "one clean, none unpaid");
    ensure_eq!(
        (wp_pages(server)?, wp_pages(writer)?),
        (1, w0),
        "the page is the server's again"
    );
    ok(sys::process_kill(p, 3), "end the writer")?;
    wait_ended(p, 3000)?;
    wp_close(&[p, mine, v, pager, ch, server, writer]);
    Ok(())
}

/// A server with no room for the page at the writeback leaves it with its payer, clean, and counts it unpaid; the server drops it with `vmo_decommit` and the payer is credited.
pub fn a_server_at_its_limit_leaves_clean_pages_with_their_payer_and_drops_them() -> Outcome {
    let root = root_job()?;
    let (server, writer) = (wp_job(root, 64)?, wp_job(root, 256)?);
    let (pager, ch, v) = wp_file(server)?;
    let (p, mine) = wp_writer(writer)?;
    let w0 = wp_pages(writer)?;
    ensure_eq!(wp_write(mine, v)?, 0, "the write");
    // (the server's job is at its limit: nothing more fits)
    wp_limit(server, 0)?;
    ensure_eq!(
        wp_writeback(pager, v)?,
        (1, 1),
        "one made clean, one left with its payer"
    );
    ensure_eq!(
        (wp_pages(server)?, wp_pages(writer)?),
        (0, w0 + 1),
        "the writer still pays"
    );
    ensure_eq!(fp_dirty(pager, v, 1)?.2.len(), 0, "the page is clean");
    ok(
        sys::vmo_decommit(v, 0, FP_PAGE),
        "the server drops the clean page",
    )?;
    ensure_eq!(wp_pages(writer)?, w0, "the writer is credited by the drop");
    ensure_eq!(wp_pages(server)?, 0, "and the server was never charged");
    ok(sys::process_kill(p, 3), "end the writer")?;
    wait_ended(p, 3000)?;
    wp_close(&[p, mine, v, pager, ch, server, writer]);
    Ok(())
}

/// A writer that is gone leaves its page charged to its job until the page is written back or dropped; the writeback credits it, and the job's usage is then none.
pub fn a_dead_writers_pages_are_credited_when_they_are_written_back() -> Outcome {
    let root = root_job()?;
    let (server, writer) = (wp_job(root, 64)?, wp_job(root, 256)?);
    let (pager, ch, v) = wp_file(server)?;
    let (p, mine) = wp_writer(writer)?;
    ensure_eq!(wp_write(mine, v)?, 0, "the write");
    ok(sys::process_kill(p, 3), "kill the writer")?;
    wait_ended(p, 3000)?;
    sys::handle_close(p);
    sys::handle_close(mine);
    job_settled(writer, R::Processes, 0)?;
    ensure_eq!(
        wp_pages(writer)?,
        1,
        "the dirty page outlives the writer's processes"
    );
    ensure_eq!(wp_writeback(pager, v)?, (1, 0), "written back, none unpaid");
    ensure_eq!(wp_pages(writer)?, 0, "the dead writer's page is credited");
    ensure_eq!(wp_pages(server)?, 1, "and the server's again");
    wp_close(&[v, pager, ch, server, writer]);
    Ok(())
}

/// An unpaid page (clean, still its first writer's) that a second job dirties leaves the first: the second pays for it.
pub fn an_unpaid_page_dirtied_by_a_second_job_leaves_the_first() -> Outcome {
    let root = root_job()?;
    let (server, w1, w2) = (wp_job(root, 64)?, wp_job(root, 256)?, wp_job(root, 256)?);
    let (pager, ch, v) = wp_file(server)?;
    let (p1, m1) = wp_writer(w1)?;
    let (p2, m2) = wp_writer(w2)?;
    let (a0, b0) = (wp_pages(w1)?, wp_pages(w2)?);
    ensure_eq!(wp_write(m1, v)?, 0, "the first writer");
    wp_limit(server, 0)?;
    ensure_eq!(
        wp_writeback(pager, v)?,
        (1, 1),
        "unpaid: the server has no room"
    );
    ensure_eq!(wp_pages(w1)?, a0 + 1, "the first writer still pays");
    ensure_eq!(wp_write(m2, v)?, 0, "the second writer");
    ensure_eq!(
        (wp_pages(w1)?, wp_pages(w2)?),
        (a0, b0 + 1),
        "the page left the first writer"
    );
    for p in [p1, p2] {
        ok(sys::process_kill(p, 3), "end a writer")?;
        wait_ended(p, 3000)?;
    }
    wp_close(&[p1, m1, p2, m2, v, pager, ch, server, w1, w2]);
    Ok(())
}

/// A store through a mapping is paid for by the job of the process that stores: the file is the server job's, the storing thread is this process's. The fault makes no charge (`debug_stat` 265 stays where it
/// was: moving a page between payers is no new charge) and the server's job pays one page less.
pub fn a_store_through_a_mapping_is_paid_by_the_storing_job() -> Outcome {
    let root = root_job()?;
    let server = wp_job(root, 64)?;
    let (pager, ch, v) = wp_file(server)?;
    let at = ok(
        sys::process_map_anywhere(me()?, v, 0, FP_PAGE, PF_R | PF_W | MW),
        "map the file",
    )?
    .a1 as u64;
    ensure_eq!(wp_pages(server)?, 1, "the server holds the page");
    // (STR22: the store waits for the pager's leave: given for the page)
    ok(sys::pager_grant(pager, v, 0, FP_PAGE), "leave for the page")?;
    // (read it first: the table is built, and the store is a fault on a mapped, clean page)
    // SAFETY: the page was just mapped readable and nothing else uses it.
    let _ = unsafe { core::ptr::read_volatile(at as *const u8) };
    let before = sys::debug_stat(265);
    TD_ADDR.store(at, Ordering::SeqCst);
    TD_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(td_storer, 0)?;
    wait_signal(t, sig::TERMINATED, 2000, "the store goes through")?;
    sys::handle_close(t);
    ensure_eq!(TD_DONE.load(Ordering::SeqCst), 1, "the store was made");
    ensure_eq!(
        sys::debug_stat(265),
        before,
        "a store's fault made no charge (OD224 (2))"
    );
    ensure_eq!(wp_pages(server)?, 0, "the page is the storing job's now");
    ensure_eq!(fp_dirty(pager, v, 1)?.2, vec![(0, FP_PAGE)], "and is dirty");
    ok(sys::process_unmap(me()?, at), "unmap")?;
    wp_close(&[v, pager, ch, server]);
    Ok(())
}

// ---- STR6, STR25: a writer whose job is at its limit is refused at once. The writer is a crash role 87 child in a job of its own; the message `s` makes it write one
// byte to the stream it was last handed (`stream_writev` at offset 0, or an append through a stream with APPEND), and it answers the call's status.

const WD_KEY_A: u64 = 0x61;

/// A file of one page with `key` made by `pager` for `server`, supplied (clean, the server's to pay for), with a stream over it: (VMO, stream).
fn wd_file_on(pager: u64, key: u64, server: u64, flags: u64) -> Result<(u64, u64), Detail> {
    let v = ok(
        sys::pager_create_vmo_in(pager, key, FP_PAGE, rt::abi::vmo_flags::WRITER_PAYS, server),
        "pager_create_vmo in the server's job",
    )?
    .a1 as u64;
    fp_supply(pager, v, 0, 0x22)?;
    Ok((v, stream(v, flags)?))
}

/// Ask the writer to write through stream `s` (handing it a duplicate: it keeps the last handle it was given).
fn wd_ask(mine: u64, s: u64) -> Outcome {
    let dup = ok(
        sys::handle_duplicate(s, Rights::SAME.0),
        "duplicate the stream",
    )?
    .a1 as u64;
    ensure_eq!(
        sys::channel_write(mine, b"s".as_ptr(), 1, &dup, 1).status,
        0,
        "ask the writer"
    );
    Ok(())
}

/// The next request on `ch`, which must be a `WRITEBACK` request for the VMO with `key` and the whole page (the notice that a file went dirty, T317).
fn wd_request(ch: u64, key: u64) -> Outcome {
    let (k, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (k, off, len, kind),
        (key, 0, FP_PAGE, rt::abi::pager::WRITEBACK),
        "the request asks for the dirty file's write-back"
    );
    Ok(())
}

/// A writer at its limit, with file A dirty and paid for by it (see [`wd_at_limit`]).
struct WdSetup {
    /// The writer's process and its channel.
    p: u64,
    mine: u64,
    /// A's pager, its request channel, the VMO and a stream over it.
    pager: u64,
    ch: u64,
    a: u64,
    sa: u64,
    /// The writer's job's pages, which are also its limit.
    used: u64,
}

/// A writer in job `w`, with file A dirtied by it (it pays one page) and then its job's limit lowered to what it uses.
fn wd_at_limit(server: u64, w: u64) -> Result<WdSetup, Detail> {
    let s = wd_dirty_a(server, w)?;
    wp_limit(w, s.used)?;
    Ok(s)
}

/// [`wd_at_limit`] without the limit: the writer in job `w` has dirtied file A and pays a page for it.
fn wd_dirty_a(server: u64, w: u64) -> Result<WdSetup, Detail> {
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    let (a, sa) = wd_file_on(pager, WD_KEY_A, server, ast::WRITE)?;
    let (p, mine) = wp_writer(w)?;
    wd_ask(mine, sa)?;
    ensure_eq!(
        policy_child_answer(mine, "the first write")?,
        0,
        "the first write"
    );
    // (the notice of A's dirty page: the kernel owes one to the pager of every file that goes dirty, and the memory worker sends it, so it **is** the next request, and is read here, not guessed at with a
    // timed look. The bound of the read is only how long a missing notice is waited for before the test fails)
    wd_request(ch, WD_KEY_A)?;
    let used = wp_pages(w)?;
    Ok(WdSetup {
        p,
        mine,
        pager,
        ch,
        a,
        sa,
        used,
    })
}

/// Ask the writer for a one-byte write through `s` (message `q`): its status, and `a2` of the call, the one bit that says whether pages not written back yet hold the room.
fn wd_try(mine: u64, s: u64) -> Result<(i32, u64), Detail> {
    let dup = ok(
        sys::handle_duplicate(s, Rights::SAME.0),
        "duplicate the stream",
    )?
    .a1 as u64;
    ensure_eq!(
        sys::channel_write(mine, b"q".as_ptr(), 1, &dup, 1).status,
        0,
        "ask the writer"
    );
    let status = policy_child_answer(mine, "the refused write")?;
    wait_signal(mine, sig::READABLE, 2000, "the writer's a2")?;
    let mut b = [0u8; 8];
    ok(
        sys::channel_read(mine, b.as_mut_ptr(), 8, core::ptr::null_mut(), 0),
        "read a2",
    )?;
    Ok((status, u64::from_le_bytes(b)))
}

/// STR25 (OD451: a call never waits for room). A write at its job's limit with nothing moved answers QUOTA **at once**, whether the pages that hold the room are written back or not, and `a2` says
/// if pages of files that are not written back yet are paid for at or below the job that refused: 1 with file A dirty and paid for by the writer while it writes file B (of another pager), 0
/// with anonymous memory only. The pager is sent nothing. The answer is the same when asked again; after the test's pager has written A back, the write goes through.
pub fn a_write_at_the_limit_answers_at_once_and_says_if_unwritten_pages_hold_the_room() -> Outcome {
    let root = root_job()?;
    let (server, w, w2) = (wp_job(root, 64)?, wp_job(root, 256)?, wp_job(root, 256)?);
    // (dirty pages of file A hold the room)
    let WdSetup {
        p,
        mine,
        pager,
        ch,
        a,
        sa,
        used,
    } = wd_at_limit(server, w)?;
    let (pager_b, ch_b, b) = wp_file(server)?;
    let sb = stream(b, ast::WRITE)?;
    for round in 0..2 {
        ensure_eq!(
            wd_try(mine, sb)?,
            (S::Quota.code(), 1),
            "QUOTA at once, and the job pays for pages not written back yet (round {round})"
        );
        ensure!(
            !request_waiting(ch, 20) && !request_waiting(ch_b, 20),
            "no pager was sent anything"
        );
        ensure_eq!(wp_pages(w)?, used, "nothing was charged");
    }
    ensure_eq!(wp_writeback(pager, a)?, (1, 0), "A is written back");
    ensure_eq!(
        wd_try(mine, sb)?.0,
        0,
        "the write goes through once the pages are written back"
    );
    ensure_eq!(wp_pages(w)?, used, "B's page took the room A's left");
    ok(sys::process_kill(p, 3), "end the writer")?;
    wait_ended(p, 3000)?;
    wp_close(&[p, mine, a, sa, b, sb, pager, ch, pager_b, ch_b]);
    // (anonymous memory only: nothing written back could make room)
    let (pager_c, ch_c, c) = wp_file(server)?;
    let sc = stream(c, ast::WRITE)?;
    let (p2, m2) = wp_writer(w2)?;
    let used2 = wp_pages(w2)?;
    wp_limit(w2, used2)?;
    ensure_eq!(
        wd_try(m2, sc)?,
        (S::Quota.code(), 0),
        "QUOTA at once, and no unwritten page is paid for"
    );
    ensure!(!request_waiting(ch_c, 20), "the pager was sent nothing");
    ensure_eq!(wp_pages(w2)?, used2, "nothing was charged");
    ok(sys::process_kill(p2, 3), "end the writer")?;
    wait_ended(p2, 3000)?;
    wp_close(&[p2, m2, c, sc, pager_c, ch_c, server, w, w2]);
    Ok(())
}

/// The refusing level may be a job above the writer's, and its count is the subtree's: with the writer's job and a sibling's under a parent that is full, the writer (who pays for no dirty page) is
/// answered QUOTA at once and `a2` is 1 while a file's page the **sibling** paid for is not written back, though writing it back would give no room there (the page's charge goes to the server's job
/// under the same parent); it is 0 after the write-back, when none is left.
///
/// Mutation check: read the count of the writer's own job (`Jobs::dirty_paid` of the call's job) instead of the refusing one's and the first answer is 0: the test fails.
pub fn a_write_refused_above_the_writers_job_counts_the_pages_below_the_level() -> Outcome {
    let root = root_job()?;
    let parent = wp_job(root, 512)?;
    let (server, w, sibling) = (
        wp_job(parent, 64)?,
        wp_job(parent, 256)?,
        wp_job(parent, 256)?,
    );
    // (the sibling's writer dirties A and pays a page for it)
    let WdSetup {
        p: p2,
        mine: m2,
        pager,
        ch,
        a,
        sa,
        ..
    } = wd_dirty_a(server, sibling)?;
    let (pager_f, ch_f, f) = wp_file(server)?;
    let sf = stream(f, ast::WRITE | ast::APPEND)?;
    // (the writer pays for no dirty page; the parent is full from here)
    let (p, mine) = wp_writer(w)?;
    let used = wp_pages(parent)?;
    wp_limit(parent, used)?;
    ensure_eq!(
        wd_try(mine, sf)?,
        (S::Quota.code(), 1),
        "QUOTA at once at the parent's limit, with a page of the sibling's below it not written back"
    );
    ensure!(!request_waiting(ch, 20), "the pager was sent nothing");
    ensure_eq!(wp_writeback(pager, a)?, (1, 0), "A is written back");
    ensure_eq!(
        wd_try(mine, sf)?,
        (S::Quota.code(), 0),
        "no room came at the parent, and no page is left to write back"
    );
    ensure_eq!(wp_pages(parent)?, used, "nothing was charged");
    for q in [p, p2] {
        ok(sys::process_kill(q, 3), "end a writer")?;
        wait_ended(q, 3000)?;
    }
    wp_close(&[
        p, mine, p2, m2, a, sa, f, sf, pager, ch, pager_f, ch_f, server, w, sibling, parent,
    ]);
    Ok(())
}

/// A write that has moved bytes and is then refused at the limit returns the **short count** at once, though pages of its own are dirty. The write is a chunk (64 KiB, 16 pages) and one page more; the room is the chunk's pages, so the first chunk goes and the next is refused.
pub fn a_write_that_has_written_returns_the_short_count_and_does_not_wait() -> Outcome {
    let root = root_job()?;
    let (server, w) = (wp_job(root, 64)?, wp_job(root, 256)?);
    let WdSetup {
        p,
        mine,
        pager,
        ch,
        a,
        sa,
        used,
    } = wd_at_limit(server, w)?;
    let (pager_f, ch_f, f) = wp_file(server)?;
    let sf = stream(f, ast::WRITE | ast::APPEND)?;
    let chunk_pages = rt::abi::stream::CHUNK as u64 / FP_PAGE;
    wp_limit(w, used + chunk_pages)?;
    let dup = ok(
        sys::handle_duplicate(sf, Rights::SAME.0),
        "duplicate the stream",
    )?
    .a1 as u64;
    ensure_eq!(
        sys::channel_write(mine, b"S".as_ptr(), 1, &dup, 1).status,
        0,
        "ask for a chunk and a page"
    );
    ensure_eq!(
        policy_child_answer(mine, "the write of a chunk and a page")?,
        0,
        "a short count is a success"
    );
    wait_signal(mine, sig::READABLE, 2000, "the count")?;
    let mut b = [0u8; 8];
    ok(
        sys::channel_read(mine, b.as_mut_ptr(), 8, core::ptr::null_mut(), 0),
        "read the count",
    )?;
    ensure_eq!(
        u64::from_le_bytes(b),
        rt::abi::stream::CHUNK as u64,
        "the first chunk was written, and the write did not wait for the rest"
    );
    ensure_eq!(
        wp_pages(w)?,
        used + chunk_pages,
        "the pages that fit were charged"
    );
    ok(sys::process_kill(p, 3), "end the writer")?;
    wait_ended(p, 3000)?;
    wp_close(&[p, mine, a, sa, f, sf, pager, ch, pager_f, ch_f, server, w]);
    Ok(())
}

/// STR18: a VMO made by `vmo_create(bytes)` has content size `bytes`, exactly: a stream reads its bytes and stops there, with no `vmo_set_content_size` first; the VMO topic says so.
pub fn a_fresh_vmo_streams_its_bytes() -> Outcome {
    let v = ok(sys::vmo_create_bytes(5000, 0, 0), "vmo_create(5000)")?.a1 as u64;
    let data: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8 + 1).collect();
    ok(sys::vmo_write(v, 0, data.as_ptr(), data.len()), "fill")?;
    ensure_eq!(
        vmo_info(v)?.content_size,
        5000,
        "the content size at creation"
    );
    ensure!(
        vmo_info(v)?.modified_ns != 0,
        "a modification time at creation"
    );
    let s = stream(v, ast::READ)?;
    ensure_eq!(
        read_all(s, 6000)?,
        data,
        "the stream reads the 5000 bytes and stops"
    );
    ensure_eq!(end_of(s)?, 5000, "the end of the file");
    // (a view and a granter need no size first either)
    let view = ok(
        sys::file_create(v, u64::from(Rights::FILE.0), 0),
        "a view of a plain VMO",
    )?
    .a1 as u64;
    let pager = ok(sys::pager_create(), "pager_create")?;
    let w = ok(
        sys::vmo_create_flags(1, 0, rt::abi::vmo_flags::RESIZABLE),
        "a resizable VMO",
    )?
    .a1 as u64;
    ok(
        sys::pager_attach_grants(pager.a1 as u64, w, 9),
        "a plain VMO takes a granter",
    )?;
    ensure_eq!(vmo_info(w)?.limit, 4096, "the limit is the content's page");
    ensure_eq!(vmo_info(v)?.limit, u64::MAX, "no granter: no limit");
    for h in [s, v, view, w, pager.a1 as u64, pager.a2 as u64] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR18: a child of any length has that length as its content size: a read-only child of 5000 bytes of a larger VMO streams its 5000 bytes and no more, and refuses a WRITE stream.
pub fn a_read_only_child_of_exact_length_streams_its_file() -> Outcome {
    let parent = vmo(2)?;
    let data = [0x5cu8; 8192];
    ok(
        sys::vmo_write(parent, 0, data.as_ptr(), data.len()),
        "fill the parent",
    )?;
    let ro = weaker(
        parent,
        Rights::DUPLICATE.0
            | Rights::READ.0
            | rt::abi::rights::VmoRights::MAP.bits()
            | Rights::INSPECT.0,
    )?;
    let c = ok(
        sys::vmo_create_child(ro, 0, 5000, 0, rt::abi::child_flags::PRIVATE),
        "a child of 5000 bytes",
    )?
    .a1 as u64;
    ensure_eq!(
        vmo_info(c)?.content_size,
        5000,
        "the child's content size is its length"
    );
    let s = stream(c, ast::READ)?;
    ensure_eq!(
        read_all(s, 8192)?,
        vec![0x5cu8; 5000],
        "the stream stops at the end of the file"
    );
    ensure_eq!(
        st(sys::stream_create(c, ast::WRITE, 0, 0)),
        Some(S::AccessDenied),
        "a read-only child is not written"
    );
    ensure_eq!(
        st(sys::vmo_create_child(
            ro,
            1,
            100,
            0,
            rt::abi::child_flags::PRIVATE
        )),
        Some(S::InvalidArgs),
        "the offset is still a page's"
    );
    for h in [s, c, ro, parent] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR18: no adoption: a growth of the content reads zeros from the old end, whatever the pages held.
pub fn a_first_growth_of_the_content_reads_zeros() -> Outcome {
    let v = ok(
        sys::vmo_create_flags(2, 0, rt::abi::vmo_flags::RESIZABLE),
        "vmo_create",
    )?
    .a1 as u64;
    let data = [0xabu8; 8192];
    ok(sys::vmo_write(v, 0, data.as_ptr(), data.len()), "fill")?;
    ok(sys::vmo_set_content_size(v, 100), "shrink")?;
    ok(sys::vmo_set_content_size(v, 6000), "grow")?;
    let s = stream(v, ast::READ)?;
    let got = read_all(s, 6000)?;
    ensure_eq!(got.len(), 6000, "the file is as long as its size");
    ensure!(
        got[..100].iter().all(|&b| b == 0xab),
        "the bytes below are kept"
    );
    ensure!(
        got[100..].iter().all(|&b| b == 0),
        "the growth reads zeros: nothing is adopted"
    );
    // (a size a `vmo_set_size` growth makes room for is not content)
    ok(sys::vmo_set_size(v, 3 * 4096), "vmo_set_size grows")?;
    ensure_eq!(
        vmo_info(v)?.content_size,
        6000,
        "vmo_set_size raises no content"
    );
    ok(
        sys::vmo_set_size(v, 4096),
        "vmo_set_size shrinks below the content",
    )?;
    ensure_eq!(
        vmo_info(v)?.content_size,
        4096,
        "a shrink below the content cuts it"
    );
    sys::handle_close(s);
    sys::handle_close(v);
    Ok(())
}

/// STR18, STR22: a pager's VMO is a file, so a READ stream over it reads the supplied pages and a WRITE stream over it is its server's own side (no grant is asked); its
/// content size can be set; and a granter cannot be named for it (its own pager grants). A memory that is no file (a LARGE VMO) is refused a WRITE stream.
pub fn a_stream_over_a_pagers_vmo_is_the_servers_own_side() -> Outcome {
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    let v = ok(sys::pager_create_vmo(pager, 3, 4096, 0), "a pager's VMO")?.a1 as u64;
    fp_supply(pager, v, 0, 0x37)?;
    let s = stream(v, ast::READ)?;
    ensure_eq!(
        read_all(s, 4096)?,
        vec![0x37u8; 4096],
        "the stream reads the supplied page"
    );
    let w = ok(
        sys::stream_create(v, ast::WRITE, 0, 0),
        "a WRITE stream over a pager's VMO",
    )?
    .a1 as u64;
    ok(
        sys::vmo_set_content_size(v, 10),
        "a content size over a pager's VMO",
    )?;
    ensure_eq!(vmo_info(v)?.content_size, 10, "the content size is set");
    ensure_eq!(
        st(sys::pager_attach_grants(pager, v, 5)),
        Some(S::BadState),
        "a granter over a pager's VMO: its size never changes, so no pager's growth is allowed by another"
    );
    // (a LARGE VMO is none either, and is refused a WRITE stream; the content size and a granter need RESIZE, which no memory but a file has since STR22, so that their NOT_SUPPORTED is no longer reached by a call)
    let large = ok(
        sys::vmo_create_flags(512, 0, rt::abi::vmo_flags::LARGE),
        "a LARGE VMO",
    )?
    .a1 as u64;
    ensure_eq!(
        st(sys::stream_create(large, ast::WRITE, 0, 0)),
        Some(S::NotSupported),
        "a WRITE stream over a LARGE VMO"
    );
    for h in [large, w, s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR18 (item 11): a stream write commits a RESERVE VMO's pages only for a file with a granter or a stream made from a handle with COMMIT; with neither it stops at the first uncommitted page and the
/// creating job is charged nothing.
pub fn a_stream_without_commit_cannot_commit_a_reserve_vmo() -> Outcome {
    let v = ok(
        sys::vmo_create_bytes(
            8192,
            0,
            rt::abi::vmo_flags::RESIZABLE | rt::abi::vmo_flags::RESERVE,
        ),
        "a RESERVE VMO",
    )?
    .a1 as u64;
    let nocommit = weaker(
        v,
        Rights::VMO.0 & !rt::abi::rights::VmoRights::COMMIT.bits(),
    )?;
    let buf = buf_map(4096, 0x66)? as u64;
    let iov = [buf, 100u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
    let s = stream(nocommit, ast::WRITE)?;
    ensure_eq!(
        st(sys::stream_writev(s, args.as_ptr(), 32)),
        Some(S::BadState),
        "no COMMIT and no granter: nothing commits the page"
    );
    ensure_eq!(
        vmo_info(v)?.committed_pages,
        0,
        "nothing was committed or charged"
    );
    // (a stream made from a handle with COMMIT writes)
    let s2 = stream(v, ast::WRITE)?;
    let r = sys::stream_writev(s2, args.as_ptr(), 32);
    ensure_eq!(
        (r.status, r.a1),
        (0, 100),
        "COMMIT on the handle: the write commits"
    );
    ensure_eq!(vmo_info(v)?.committed_pages, 1, "one page committed");
    for h in [s, s2, nocommit, v] {
        sys::handle_close(h);
    }
    Ok(())
}

/// One stream read of `S18_LEN` bytes at the start of stream `S18_STREAM`; the status and the count are left in `S18_STATUS` and `S18_GOT`.
extern "C" fn s18_reader(_: usize) -> ! {
    let r = sys::stream_xfer(
        S18_STREAM.load(Ordering::SeqCst),
        false,
        S18_BUF.load(Ordering::SeqCst) as *mut u8,
        S18_LEN.load(Ordering::SeqCst) as usize,
        0,
    );
    S18_STATUS.store(r.status as i64 as u64, Ordering::SeqCst);
    S18_GOT.store(r.a1 as u64, Ordering::SeqCst);
    S18_DONE.store(1, Ordering::SeqCst);
    sys::thread_exit(0)
}

static S18_STREAM: AtomicU64 = AtomicU64::new(0);
static S18_BUF: AtomicU64 = AtomicU64::new(0);
static S18_LEN: AtomicU64 = AtomicU64::new(0);
static S18_STATUS: AtomicU64 = AtomicU64::new(0);
static S18_GOT: AtomicU64 = AtomicU64::new(0);
static S18_DONE: AtomicU32 = AtomicU32::new(0);

/// A stream `s` of a VMO whose page `page` nobody has supplied is read by another thread, which asks the pager on `ch` and waits; the caller answers the request for `page` of the VMO `supply_to`
/// (the pager's VMO that the pages are really in) with `fill`, and the read ends with `len` bytes, every one of them `fill` where the page is. (STR18, review item 3: the read gate lets
/// these kinds through, and a read that blocks on a page is answered when the pager supplies it.)
fn s18_blocked_read(
    s: u64,
    (pager, ch): (u64, u64),
    supply_to: u64,
    (page, len, fill): (u64, u64, u8),
) -> Outcome {
    S18_STREAM.store(s, Ordering::SeqCst);
    S18_BUF.store(buf_map(len, 0)? as u64, Ordering::SeqCst);
    S18_LEN.store(len, Ordering::SeqCst);
    S18_DONE.store(0, Ordering::SeqCst);
    S18_STATUS.store(u64::MAX, Ordering::SeqCst);
    let t = new_thread(s18_reader, 0)?;
    let (_, off, _, kind) = pager_request(ch)?;
    ensure_eq!(
        (off, kind),
        (page * 4096, rt::abi::pager::READ),
        "the read asks for the page"
    );
    ensure_eq!(S18_DONE.load(Ordering::SeqCst), 0, "and waits for it");
    fp_supply(pager, supply_to, page, fill)?;
    wait_signal(t, sig::TERMINATED, 3000, "the reader ends")?;
    sys::handle_close(t);
    ensure_eq!(S18_STATUS.load(Ordering::SeqCst), 0, "the read is OK");
    ensure_eq!(S18_GOT.load(Ordering::SeqCst), len, "every byte");
    // SAFETY: the buffer was mapped for `len` bytes by `buf_map` above and the reader has ended.
    let got = unsafe {
        core::slice::from_raw_parts(S18_BUF.load(Ordering::SeqCst) as *const u8, len as usize)
    };
    ensure!(
        got[(page * 4096) as usize..].iter().all(|&b| b == fill),
        "the supplied page's bytes"
    );
    Ok(())
}

/// STR18 (review item 3): a READ stream over a pager's VMO that is not a file, and over a child of a pager's VMO (a pager above it), blocks on a page nobody has supplied until the pager
/// supplies it, and reads it.
pub fn a_stream_read_waits_for_a_page_of_a_pagers_vmo_and_of_its_child() -> Outcome {
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    let v = ok(
        sys::pager_create_vmo(pager, 3, 2 * 4096, 0),
        "a pager's VMO",
    )?
    .a1 as u64;
    fp_supply(pager, v, 0, 0x11)?;
    let s = stream(v, ast::READ)?;
    s18_blocked_read(s, (pager, ch), v, (1, 8192, 0x22))?;
    // (STR20: a private copy of it is a File's copy, never a VMO's child: a pager above it, and its length not a whole number of pages)
    ensure_eq!(
        st(sys::vmo_create_child(
            v,
            0,
            8000,
            0,
            rt::abi::child_flags::PRIVATE
        )),
        Some(S::NotSupported),
        "no VMO's child has a pager above it"
    );
    let fv = view(v)?;
    let c = ok(
        sys::file_copy(fv, 0, 8000, 0, 0),
        "a copy of a File over a pager's VMO",
    )?
    .a1 as u64;
    ensure_eq!(file_info(c)?.content_size, 8000, "the copy's own length");
    let v2 = ok(
        sys::pager_create_vmo(pager, 4, 2 * 4096, 0),
        "a second pager's VMO",
    )?
    .a1 as u64;
    let fv2 = view(v2)?;
    let c2 = ok(
        sys::file_copy(fv2, 0, 8000, 0, 0),
        "a copy of a File over the second",
    )?
    .a1 as u64;
    let s2 = stream(c2, ast::READ)?;
    // (the child's page 0 is the parent's page 0: the read asks the pager for it)
    S18_STREAM.store(s2, Ordering::SeqCst);
    S18_BUF.store(buf_map(8000, 0)? as u64, Ordering::SeqCst);
    S18_LEN.store(8000, Ordering::SeqCst);
    S18_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(s18_reader, 0)?;
    let (_, off, _, kind) = pager_request(ch)?;
    ensure_eq!(
        (off, kind),
        (0, rt::abi::pager::READ),
        "the child's read asks for its parent's first page"
    );
    fp_supply(pager, v2, 0, 0x33)?;
    // (its second page, asked for next)
    let (_, off, _, _) = pager_request(ch)?;
    ensure_eq!(off, 4096, "then the second page");
    fp_supply(pager, v2, 1, 0x44)?;
    wait_signal(t, sig::TERMINATED, 3000, "the child's reader ends")?;
    sys::handle_close(t);
    ensure_eq!(
        S18_STATUS.load(Ordering::SeqCst),
        0,
        "the child's read is OK"
    );
    ensure_eq!(
        S18_GOT.load(Ordering::SeqCst),
        8000,
        "the child's own length"
    );
    // (a copy that is not writable has no WRITE to make a stream with: ACCESS_DENIED; a writable one has, and a stream write over any copy is NOT_SUPPORTED)
    ensure_eq!(
        st(sys::stream_create(c2, ast::WRITE, 0, 0)),
        Some(S::AccessDenied),
        "no WRITE stream over a copy that is not writable"
    );
    let w2 = ok(
        sys::file_copy(fv2, 0, 8000, 0, rt::abi::file_copy_flags::WRITABLE),
        "a writable copy",
    )?
    .a1 as u64;
    ensure_eq!(
        st(sys::stream_create(w2, ast::WRITE, 0, 0)),
        Some(S::NotSupported),
        "no WRITE stream over a copy with a pager above it"
    );
    sys::handle_close(w2);
    for h in [s, s2, c, c2, v, v2, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// The LARGE half of `a_stream_reads_a_large_vmo_and_a_dma_vmo_and_not_device_memory` (2 MiB blocks; a machine short of them says NO_MEMORY, and the other cases still run).
fn s18_large_vmo_reads(data: &[u8; 64]) -> Result<(), Detail> {
    let l = sys::vmo_create_bytes(2 << 20, 0, rt::abi::vmo_flags::LARGE);
    if l.status == 0 {
        let l = l.a1 as u64;
        ok(
            sys::vmo_write(l, 4096, data.as_ptr(), 64),
            "fill the LARGE VMO",
        )?;
        ensure_eq!(
            vmo_info(l)?.content_size,
            2 << 20,
            "a LARGE VMO's content size is its size"
        );
        let s = stream(l, ast::READ)?;
        let mut out = [0u8; 4096 + 64];
        let r = sys::stream_xfer(s, false, out.as_mut_ptr(), out.len(), 0);
        ensure_eq!(
            (r.status, r.a1),
            (0, out.len()),
            "the stream reads the LARGE VMO"
        );
        ensure!(
            out[..4096].iter().all(|&b| b == 0),
            "its first page is zeros"
        );
        ensure_eq!(&out[4096..], &data[..], "and the bytes it was written");
        ensure_eq!(
            st(sys::stream_create(l, ast::WRITE, 0, 0)),
            Some(S::NotSupported),
            "no WRITE stream over a LARGE VMO"
        );
        sys::handle_close(s);
        sys::handle_close(l);
    } else {
        ensure_eq!(st(l), Some(S::NoMemory), "a LARGE VMO, or no 2 MiB block");
    }
    Ok(())
}

/// STR18 (review item 3): a READ stream reads a LARGE VMO and a DMA VMO (neither is written by a stream), and is refused device memory.
pub fn a_stream_reads_a_large_vmo_and_a_dma_vmo_and_not_device_memory() -> Outcome {
    let res = ok(rt::roots::resource(), "the root resource")?.a1 as u64;
    let data = [0x6du8; 64];
    s18_large_vmo_reads(&data)?;
    let d = ok(sys::vmo_create_dma_in(res, 1, 0), "a DMA VMO")?.a1 as u64;
    ok(sys::vmo_write(d, 0, data.as_ptr(), 64), "fill the DMA VMO")?;
    ensure_eq!(
        vmo_info(d)?.content_size,
        4096,
        "a DMA VMO's content size is its size"
    );
    let s = stream(d, ast::READ)?;
    let mut out = [0u8; 64];
    let r = sys::stream_xfer(s, false, out.as_mut_ptr(), out.len(), 0);
    ensure_eq!((r.status, r.a1), (0, 64), "the stream reads the DMA VMO");
    ensure_eq!(out, data, "its bytes");
    ensure_eq!(
        st(sys::stream_create(d, ast::WRITE, 0, 0)),
        Some(S::NotSupported),
        "no WRITE stream over a DMA VMO"
    );
    sys::handle_close(s);
    sys::handle_close(d);
    // (device memory: no stream of either kind)
    let dev = ok(sys::vmo_create_physical(res, RTC_PA, 4096), "device memory")?.a1 as u64;
    ensure_eq!(
        st(sys::stream_create(dev, ast::READ, 0, 0)),
        Some(S::NotSupported),
        "no READ stream over device memory"
    );
    ensure_eq!(
        st(sys::stream_create(dev, ast::WRITE, 0, 0)),
        Some(S::NotSupported),
        "no WRITE stream over device memory"
    );
    sys::handle_close(dev);
    Ok(())
}

/// STR18 (review item 1): a stream made from a handle without RESIZE takes only the bytes that fit in the size a RESIZABLE VMO has, when the file has no granter: the VMO is not grown, and its
/// creator is charged for no page, however far the write reaches.
pub fn a_stream_without_resize_grows_no_vmo_that_has_no_granter() -> Outcome {
    let v = ok(
        sys::vmo_create_flags(1, 0, rt::abi::vmo_flags::RESIZABLE),
        "a RESIZABLE VMO",
    )?
    .a1 as u64;
    let writer = weaker(
        v,
        Rights::VMO.0 & !rt::abi::rights::VmoRights::RESIZE.bits(),
    )?;
    let buf = buf_map(2 * 4096, 0x77)? as u64;
    let far = ok(
        sys::stream_create(writer, ast::WRITE, 50 * 4096, 0),
        "a stream at 50 pages",
    )?
    .a1 as u64;
    let iov = [buf, 10u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, AT];
    ensure_eq!(
        st(sys::stream_writev(far, args.as_ptr(), 32)),
        Some(S::InvalidArgs),
        "ten bytes at 50 pages: none fits"
    );
    ensure_eq!(sys::vmo_size(v).a1 as u64, 4096, "the VMO was not grown");
    // (a write that begins inside takes what fits)
    let near = stream(writer, ast::WRITE)?;
    let iov = [buf, 2 * 4096u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
    let r = sys::stream_writev(near, args.as_ptr(), 32);
    ensure_eq!(
        (r.status, r.a1),
        (0, 4096),
        "a write across the end is short"
    );
    ensure_eq!(sys::vmo_size(v).a1 as u64, 4096, "still not grown");
    ensure_eq!(
        vmo_info(v)?.content_size,
        4096,
        "the content size is the page"
    );
    // (the handle with RESIZE: the same stream grows it)
    let grow = ok(
        sys::stream_create(v, ast::WRITE, 50 * 4096, 0),
        "a stream at 50 pages with RESIZE",
    )?
    .a1 as u64;
    let iov = [buf, 10u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, AT];
    let r = sys::stream_writev(grow, args.as_ptr(), 32);
    ensure_eq!(
        (r.status, r.a1),
        (0, 10),
        "a stream made from a handle with RESIZE grows it"
    );
    ensure_eq!(sys::vmo_size(v).a1 as u64, 51 * 4096, "51 pages");
    // (a RESERVE VMO: a write that is refused for want of COMMIT leaves it as it was, with RESIZE or without)
    let rv = ok(
        sys::vmo_create_bytes(
            4 * 4096,
            0,
            rt::abi::vmo_flags::RESIZABLE | rt::abi::vmo_flags::RESERVE,
        ),
        "a RESERVE VMO",
    )?
    .a1 as u64;
    let nocommit = weaker(
        rv,
        Rights::VMO.0 & !rt::abi::rights::VmoRights::COMMIT.bits(),
    )?;
    let far2 = ok(
        sys::stream_create(nocommit, ast::WRITE, 99 * 4096, 0),
        "a stream at 99 pages",
    )?
    .a1 as u64;
    let near2 = stream(nocommit, ast::WRITE)?;
    let big = buf_map(100 * 4096, 0x55)? as u64;
    let iov_big = [big, 100 * 4096u64];
    let args_big = [ast::ARGS_V1, iov_big.as_ptr() as u64, 1, 0];
    let args_far = [ast::ARGS_V1, iov_big.as_ptr() as u64, 1, AT];
    ensure!(
        st(sys::stream_writev(far2, args_far.as_ptr(), 32)).is_some_and(|s| s != S::Ok),
        "a write at 99 pages of a RESERVE VMO with no COMMIT is refused"
    );
    ensure_eq!(
        st(sys::stream_writev(near2, args_big.as_ptr(), 32)),
        Some(S::BadState),
        "a write of 100 pages from the start: the first page is not committed"
    );
    ensure_eq!(
        sys::vmo_size(rv).a1 as u64,
        4 * 4096,
        "the RESERVE VMO was not grown by the refused writes"
    );
    ensure_eq!(
        vmo_info(rv)?.committed_pages,
        0,
        "and nothing was committed or charged"
    );
    for h in [far, near, grow, far2, near2, writer, nocommit, v, rv] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR18 (items 2 and 11): with a granter a write into a RESERVE VMO commits inside the grant, for a stream made after the granter was attached; a stream made before it, from a handle without COMMIT, stays
/// refused (a granter attached later does not widen a stream that exists).
pub fn a_stream_made_after_a_granter_commits_inside_the_grant() -> Outcome {
    let v = ok(
        sys::vmo_create_bytes(
            4 * 4096,
            0,
            rt::abi::vmo_flags::RESIZABLE | rt::abi::vmo_flags::RESERVE,
        ),
        "a RESERVE VMO",
    )?
    .a1 as u64;
    ok(sys::vmo_set_content_size(v, 0), "an empty file")?;
    let nocommit = weaker(
        v,
        Rights::VMO.0 & !rt::abi::rights::VmoRights::COMMIT.bits(),
    )?;
    // (STR20: the granter binds the streams made from a File; one made from a VMO handle is the server's own and has none)
    let nf = view(nocommit)?;
    let before = stream(nf, ast::WRITE)?;
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    ok(sys::pager_attach_grants(pager, v, 5), "attach the granter")?;
    let r = ok(sys::pager_grant(pager, v, 0, 2 * 4096), "grant two pages")?;
    ensure_eq!(r.a1, 2 * 4096, "two pages granted");
    let after = stream(nf, ast::WRITE)?;
    let own = stream(nocommit, ast::WRITE)?;
    let buf = buf_map(4096, 0x66)? as u64;
    let iov = [buf, 100u64];
    let args = [ast::ARGS_V1, iov.as_ptr() as u64, 1, 0];
    ensure_eq!(
        st(sys::stream_writev(before, args.as_ptr(), 32)),
        Some(S::BadState),
        "a stream made before the granter, with no COMMIT: refused"
    );
    ensure_eq!(vmo_info(v)?.committed_pages, 0, "nothing committed");
    ensure_eq!(
        st(sys::stream_writev(own, args.as_ptr(), 32)),
        Some(S::BadState),
        "a stream made from a VMO handle has no granter to commit for it, however the file's grants stand"
    );
    let r = sys::stream_writev(after, args.as_ptr(), 32);
    ensure_eq!(
        (r.status, r.a1),
        (0, 100),
        "a stream made after it writes inside the grant"
    );
    ensure_eq!(vmo_info(v)?.committed_pages, 1, "and commits the page");
    for h in [before, after, own, nf, nocommit, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

// ---- STR20: a File is an object of its own (OD445) ----

/// The kind of the object behind `h` (HANDLE_BASIC).
fn kind_of(h: u64) -> Result<u64, Detail> {
    Ok(rt::sys::handle_basic(h)
        .map_err(|r| msg_e(r.status, line!()))?
        .kind)
}

/// Every `vmo_` call answers WRONG_TYPE for a File (the checks in the resolver: before the right, before the arguments), and the four calls that take one succeed.
pub fn a_file_refuses_every_vmo_call() -> Outcome {
    let v = file(2, true, 5000)?;
    let f = view(v)?;
    ensure_eq!(kind_of(f)?, rt::abi::info::kind::FILE, "kind 20");
    ensure_eq!(file_info(f)?.content_size, 5000, "the FILE topic");
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pg, pch) = (r.a1 as u64, r.a2 as u64);
    let mut b = [0u8; 8];
    let mut topic = [0u8; rt::abi::info::VmoInfo::BYTES];
    let private = rt::abi::child_flags::PRIVATE;
    let calls = [
        ("vmo_read", sys::vmo_read(f, 0, b.as_mut_ptr(), 8)),
        ("vmo_write", sys::vmo_write(f, 0, b.as_ptr(), 8)),
        ("vmo_commit", sys::vmo_commit(f, 0, 4096)),
        ("vmo_decommit", sys::vmo_decommit(f, 0, 4096)),
        ("vmo_set_size", sys::vmo_set_size(f, 4096)),
        ("vmo_set_content_size", sys::vmo_set_content_size(f, 10)),
        (
            "vmo_create_child",
            sys::vmo_create_child(f, 0, 4096, 0, private),
        ),
        (
            "vmo_create_child (SNAPSHOT)",
            sys::vmo_create_child(f, 0, 4096, 0, rt::abi::child_flags::SNAPSHOT),
        ),
        ("vmo_seal", sys::vmo_seal(f)),
        ("vmo_create_maker", sys::vmo_create_maker(f, 0)),
        (
            "file_create (a File is made from a VMO only)",
            sys::file_create(f, u64::from(Rights::SAME.0), 0),
        ),
        ("pager_attach_grants", sys::pager_attach_grants(pg, f, 5)),
        ("pager_grant", sys::pager_grant(pg, f, 0, 4096)),
        ("pager_revoke", sys::pager_revoke(pg, f, 0, 4096)),
        (
            "the VMO topic",
            sys::object_get_info(f, rt::abi::info::VMO, &mut topic),
        ),
    ];
    for (what, r) in calls {
        ensure_eq!(st(r), Some(S::WrongType), "{what} on a File");
    }
    // what takes a File: a mapping, a stream, a read request, a private copy
    let at = ok(
        sys::process_map_anywhere(me()?, f, 0, 4096, PF_R | MW),
        "map a File",
    )?
    .a1 as u64;
    ok(sys::process_unmap(me()?, at), "unmap")?;
    let s = stream(f, ast::READ)?;
    let rq = ok(sys::vmo_read_async(f, 0, 8, 0), "a read request on a File")?.a1 as u64;
    let c = ok(sys::file_copy(f, 0, 4096, 0, 0), "a private copy of a File")?.a1 as u64;
    for h in [c, rq, s, f, v, pg, pch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A File is made from a VMO and never from a File: `file_create` on a File is WRONG_TYPE, on the VMO it is made, and its rights are the source's narrowed to what a File may carry.
pub fn a_file_cannot_be_made_from_a_file() -> Outcome {
    let v = claimed_file(1, true, 100)?;
    let f = view(v)?;
    ensure_eq!(
        st(sys::file_create(f, u64::from(Rights::SAME.0), 0)),
        Some(S::WrongType),
        "a File as the source"
    );
    ensure_eq!(
        st(sys::file_create(0xdead_0000, u64::from(Rights::SAME.0), 0)),
        Some(S::BadHandle),
        "BAD_HANDLE comes first"
    );
    let dup = ok(
        sys::handle_duplicate(f, Rights::SAME.0),
        "a duplicate of a File",
    )?
    .a1 as u64;
    ensure_eq!(
        kind_of(dup)?,
        rt::abi::info::kind::FILE,
        "a duplicate is a File"
    );
    for h in [dup, f, v] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A File never carries COMMIT, RESIZE or WAIT: `file_create` with one of them is INVALID_ARGS, and `Rights::SAME` from a maker's handle (which has all three) drops them.
pub fn a_file_never_carries_commit_resize_or_wait() -> Outcome {
    use rt::abi::rights::VmoRights;
    let v = claimed_file(1, true, 100)?;
    let never = VmoRights::COMMIT.bits() | VmoRights::RESIZE.bits() | Rights::WAIT.0;
    let have = rt::sys::handle_basic(v)
        .map_err(|r| msg_e(r.status, line!()))?
        .rights as u32;
    ensure!(
        have & Rights::WAIT.0 != 0 && have & VmoRights::RESIZE.bits() != 0,
        "the maker's handle has them"
    );
    let f = view(v)?;
    let got = rt::sys::handle_basic(f)
        .map_err(|r| msg_e(r.status, line!()))?
        .rights as u32;
    ensure_eq!(got & never, 0, "SAME drops what a File may not have");
    ensure!(got & Rights::READ.0 != 0, "and keeps the rest");
    for bit in [
        VmoRights::COMMIT.bits(),
        VmoRights::RESIZE.bits(),
        Rights::WAIT.0,
    ] {
        ensure_eq!(
            st(sys::file_create(v, u64::from(Rights::READ.0 | bit), 0)),
            Some(S::InvalidArgs),
            "a File with bit {bit:#x}"
        );
    }
    for h in [f, v] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A private copy of a File is a File (of a plain VMO's, and a pager's): kind 20, every `vmo_` call WRONG_TYPE, written through a mapping only and private, refused a WRITE stream, a copy of a
/// copy is one too, and the arguments are checked.
pub fn a_private_copy_of_a_file_is_a_file() -> Outcome {
    let v = file(2, true, 8192)?;
    ok(sys::vmo_write(v, 0, [0x31u8; 8192].as_ptr(), 8192), "fill")?;
    let f = view(v)?;
    let c = ok(
        sys::file_copy(f, 0, 8192, 0, rt::abi::file_copy_flags::WRITABLE),
        "a writable copy",
    )?
    .a1 as u64;
    ensure_eq!(kind_of(c)?, rt::abi::info::kind::FILE, "a copy is a File");
    ensure_eq!(
        file_info(c)?.flags,
        rt::abi::info::file_flags::COPY,
        "marked a copy"
    );
    let mut b = [0u8; 1];
    ensure_eq!(
        st(sys::vmo_read(c, 0, b.as_mut_ptr(), 1)),
        Some(S::WrongType),
        "no vmo_read of a copy"
    );
    ensure_eq!(
        st(sys::vmo_seal(c)),
        Some(S::WrongType),
        "no seal of a copy"
    );
    ensure_eq!(
        st(sys::vmo_write(c, 0, b.as_ptr(), 1)),
        Some(S::WrongType),
        "no vmo_write of a copy"
    );
    // written through its mapping, and private
    let at = ok(
        sys::process_map_anywhere(me()?, c, 0, 8192, PF_R | PF_W | MW),
        "map the copy",
    )?
    .a1 as u64;
    // SAFETY: `at` is the start of the 8192-byte writable mapping just made.
    unsafe { core::ptr::write_volatile(at as *mut u8, 0x77) };
    ensure_eq!(vmo_bytes(f, 0, 1)?[0], 0x31, "the file never saw it");
    ensure_eq!(vmo_bytes(c, 0, 1)?[0], 0x77, "the copy holds it");
    ensure_eq!(
        vmo_bytes(c, 4096, 1)?[0],
        0x31,
        "and the file's page it never wrote"
    );
    let mut one = [0u8; 1];
    ensure_eq!(
        st(sys::vmo_read(v, 0, one.as_mut_ptr(), 1)),
        Some(S::Ok),
        "the VMO"
    );
    ensure_eq!(one[0], 0x31, "is as it was");
    // a stream over a copy reads and is never written
    ensure_eq!(
        st(sys::stream_create(c, ast::WRITE, 0, 0)),
        Some(S::NotSupported),
        "a WRITE stream over a copy"
    );
    let s = stream(c, ast::READ)?;
    ensure_eq!(read_all(s, 1)?[0], 0x77, "a READ stream reads the copy");
    // a copy of a copy
    let c2 = ok(sys::file_copy(c, 0, 4096, 0, 0), "a copy of a copy")?.a1 as u64;
    ensure_eq!(kind_of(c2)?, rt::abi::info::kind::FILE, "a File too");
    ensure_eq!(vmo_bytes(c2, 0, 1)?[0], 0x77, "it sees what the copy wrote");
    // the arguments
    ensure_eq!(
        st(sys::file_copy(v, 0, 4096, 0, 0)),
        Some(S::WrongType),
        "a VMO is no source"
    );
    ensure_eq!(
        st(sys::file_copy(f, 1, 4096, 0, 0)),
        Some(S::InvalidArgs),
        "an offset that is not a page's"
    );
    ensure_eq!(
        st(sys::file_copy(f, 0, 4096, 0, 2)),
        Some(S::InvalidArgs),
        "a flag that is not one"
    );
    ensure_eq!(
        st(sys::file_copy(0xdead_0000, 0, 4096, 0, 0)),
        Some(S::BadHandle),
        "a stale handle"
    );
    // a copy is charged to the job it names: a job with no pages cannot pay for a writable one, and nothing is made
    let nopages = job_kb(root_job()?, u64::MAX, u64::MAX, 0, u64::MAX)?;
    let objects = objects_of(nopages)?;
    ensure_eq!(
        st(sys::file_copy(
            f,
            0,
            8192,
            nopages,
            rt::abi::file_copy_flags::WRITABLE
        )),
        Some(S::Quota),
        "a job that cannot pay for the copy"
    );
    ensure_eq!(objects_of(nopages)?, objects, "nothing was made");
    sys::handle_close(nopages);
    sys::process_unmap(me()?, at);
    for h in [c2, s, c, f, v] {
        sys::handle_close(h);
    }
    // a File over a pager's VMO is copied too
    let (pager, ch, pv) = file_pager(2 * FP_PAGE)?;
    let pf = view(pv)?;
    let pc = ok(
        sys::file_copy(pf, 0, 2 * FP_PAGE, 0, 0),
        "a copy of a pager's File",
    )?
    .a1 as u64;
    ensure_eq!(kind_of(pc)?, rt::abi::info::kind::FILE, "a File");
    for h in [pc, pf, pv, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// No VMO has a pager above it: `vmo_create_child` of a pager's VMO is NOT_SUPPORTED, PRIVATE and SNAPSHOT alike, and of a child of an ordinary VMO it is made.
pub fn a_vmo_never_has_a_pager_above_it() -> Outcome {
    let (pager, ch, v) = file_pager(2 * FP_PAGE)?;
    for (what, h) in [("a pager's VMO", v)] {
        for (how, flags) in [
            ("PRIVATE", rt::abi::child_flags::PRIVATE),
            ("SNAPSHOT", rt::abi::child_flags::SNAPSHOT),
        ] {
            ensure_eq!(
                st(sys::vmo_create_child(h, 0, FP_PAGE, 0, flags)),
                Some(S::NotSupported),
                "{how} child of {what}"
            );
        }
    }
    let o = vmo(2)?;
    let c = ok(
        sys::vmo_create_child(o, 0, 4096, 0, rt::abi::child_flags::PRIVATE),
        "a child of an ordinary VMO",
    )?
    .a1 as u64;
    let cc = ok(
        sys::vmo_create_child(c, 0, 4096, 0, rt::abi::child_flags::PRIVATE),
        "and a child of that",
    )?
    .a1 as u64;
    for h in [cc, c, o, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A stream made from a VMO handle is the server's own side: it asks no grant and raises the limit with what it writes, while the File's side (`granted`) meets it.
pub fn a_stream_made_from_the_vmo_raises_the_limit_and_asks_nobody() -> Outcome {
    let v = file(16, true, 0)?;
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    ok(
        sys::pager_attach_grants(pager, v, GRANT_KEY),
        "pager_attach_grants",
    )?;
    ensure_eq!(vmo_info(v)?.limit, 0, "no byte granted");
    let s = stream(v, ast::WRITE | ast::APPEND)?;
    let buf = buf_map(3 * 4096, 0x5a)?;
    let w = sys::stream_xfer(s, true, buf, 3 * 4096, AT);
    ensure_eq!(
        (w.status, w.a1),
        (0, 3 * 4096),
        "the server's own write goes"
    );
    fp_no_request(ch, "the server's own stream asks nobody")?;
    ensure_eq!(vmo_info(v)?.content_size, 3 * 4096, "the content grew");
    ensure!(
        vmo_info(v)?.limit >= 3 * 4096,
        "and the limit with it: {}",
        vmo_info(v)?.limit
    );
    for h in [s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A read request on a File ends at the file's last byte: of an ordinary file's VMO and a FILE pager's (whose pages the pager supplies).
pub fn a_read_request_on_a_file_stops_at_its_last_byte() -> Outcome {
    let v = file(2, true, 100)?;
    ok(sys::vmo_write(v, 0, [0x42u8; 100].as_ptr(), 100), "fill")?;
    let f = view(v)?;
    let rq = ok(sys::vmo_read_async(f, 0, 4096, 0), "a read request")?.a1 as u64;
    wait_signal(rq, sig::READABLE, 2000, "the request completes")?;
    let (_, outcome, actual, bytes) = rr_result(rq, 4096);
    ensure_eq!((outcome, actual), (0, 100), "ends at the last byte");
    ensure!(bytes.iter().all(|&b| b == 0x42), "with the file's bytes");
    sys::handle_close(rq);
    // a FILE pager's
    let (pager, ch, pv) = file_pager(100)?;
    let pf = view(pv)?;
    let rq = ok(
        sys::vmo_read_async(pf, 0, 4096, 0),
        "a request on a pager's File",
    )?
    .a1 as u64;
    let (_, off, _, kind) = pager_request(ch)?;
    ensure_eq!((off, kind), (0, rt::abi::pager::READ), "the pager is asked");
    fp_supply(pager, pv, 0, 0x11)?;
    wait_signal(rq, sig::READABLE, 2000, "the request completes")?;
    let (_, outcome, actual, _) = rr_result(rq, 4096);
    ensure_eq!((outcome, actual), (0, 100), "ends at the last byte");
    for h in [rq, pf, pv, pager, ch, f, v] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR20: what a File may do: it is mapped, a stream is made from it, a private copy is made from it and a read request reads it (the four calls that take one).
pub fn a_file_is_mapped_streamed_copied_and_read_by_request() -> Outcome {
    let v = file(1, true, 3000)?;
    let data: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8 + 1).collect();
    ok(sys::vmo_write(v, 0, data.as_ptr(), data.len()), "fill")?;
    let f = view(v)?;
    // mapped
    ensure_eq!(
        vmo_bytes(f, 0, 3000)?,
        data,
        "a mapping of the File shows the bytes"
    );
    // streamed
    let s = stream(f, ast::READ)?;
    ensure_eq!(
        read_all(s, 4000)?,
        data,
        "a stream made from the File reads them and stops at the end"
    );
    // copied
    let c = ok(sys::file_copy(f, 0, 4096, 0, 0), "a copy")?.a1 as u64;
    ensure_eq!(vmo_bytes(c, 0, 3000)?, data, "a copy shows them");
    // read by request
    let rq = ok(sys::vmo_read_async(f, 0, 4096, 0), "a read request")?.a1 as u64;
    wait_signal(rq, sig::READABLE, 2000, "the request completes")?;
    let (_, outcome, actual, bytes) = rr_result(rq, 4096);
    ensure_eq!((outcome, actual), (0, 3000), "ends at the last byte");
    ensure_eq!(&bytes[..3000], &data[..], "with the file's bytes");
    for h in [rq, c, s, f, v] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A file that grew after its File was made is read and mapped to its new end (the File shows the file's content, not the size it was made at).
pub fn a_disk_file_that_grew_is_read_and_mapped_to_its_end() -> Outcome {
    let v = file(2, true, 100)?;
    let f = view(v)?;
    ensure_eq!(file_info(f)?.content_size, 100, "made at 100 bytes");
    ok(
        sys::vmo_set_content_size(v, 5000),
        "the server grows the file",
    )?;
    ok(sys::vmo_write(v, 0, [0x42u8; 5000].as_ptr(), 5000), "fill")?;
    ensure_eq!(file_info(f)?.content_size, 5000, "the File shows it");
    let rq = ok(
        sys::vmo_read_async(f, 4096, 4096, 0),
        "a read at the new tail",
    )?
    .a1 as u64;
    wait_signal(rq, sig::READABLE, 2000, "the request completes")?;
    let (_, outcome, actual, _) = rr_result(rq, 4096);
    ensure_eq!((outcome, actual), (0, 5000 - 4096), "ends at the new end");
    ensure_eq!(
        vmo_bytes(f, 4096, 904)?,
        vec![0x42u8; 904],
        "and a mapping reaches it"
    );
    for h in [rq, f, v] {
        sys::handle_close(h);
    }
    Ok(())
}

// ---- STR21: a wait on another program is asked for (`map_flags::MAY_WAIT`) and the VMO topic says what a VMO is ----

/// A pager's VMO of one page of content, made with `flags` (WRITER_PAYS or 0), no page supplied: (pager, request channel, VMO).
fn one_page_pager_vmo(flags: u64) -> Result<(u64, u64, u64), Detail> {
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    let v = ok(
        sys::pager_create_vmo(pager, FP_KEY, FP_PAGE, flags),
        "pager_create_vmo",
    )?
    .a1 as u64;
    Ok((pager, ch, v))
}

/// A server that is sent a client's pager memory is told, at once, that mapping it is a wait it must ask for: the client's pager never answers, so a call that waited would never end. The same for a File over it,
/// a copy of the File and a copy of the copy (a private copy shows the file's pages it has not written). With the flag each maps, and a touch reads what the pager supplied.
pub fn a_server_that_maps_a_clients_pager_memory_is_told_not_stopped() -> Outcome {
    for (what, vflags) in [("a pager's VMO", 0)] {
        let (pager, ch, v) = one_page_pager_vmo(vflags)?;
        let f = view(v)?;
        let c = ok(sys::file_copy(f, 0, 4096, 0, 0), "a copy")?.a1 as u64;
        let cc = ok(sys::file_copy(c, 0, 4096, 0, 0), "a copy of the copy")?.a1 as u64;
        let all = [
            ("the VMO", v),
            ("a File", f),
            ("a copy", c),
            ("its copy", cc),
        ];
        let outside_before = file_info(f)?.outside;
        for (name, h) in all {
            ensure_eq!(
                st(sys::process_map_anywhere(me()?, h, 0, 4096, PF_R)),
                Some(S::NotSupported),
                "{what}: {name} is refused without MAY_WAIT, and the call returns (the pager never answered)"
            );
            // (a copy made with no rights flag is read-only: its writable map is refused for its rights, which come first)
            if name == "the VMO" || name == "a File" {
                ensure_eq!(
                    st(sys::process_map_anywhere(me()?, h, 0, 4096, PF_R | PF_W)),
                    Some(S::NotSupported),
                    "{what}: {name}, writable"
                );
            }
        }
        ensure_eq!(
            file_info(f)?.outside,
            outside_before,
            "{what}: a refused mapping is counted nowhere"
        );
        fp_no_request(ch, "a refused mapping asks the pager nothing")?;
        fp_supply(pager, v, 0, 0x5a)?;
        for (name, h) in all {
            let at = ok(
                sys::process_map_anywhere(me()?, h, 0, 4096, PF_R | MW),
                "map with MAY_WAIT",
            )?
            .a1 as u64;
            // SAFETY: `at` is the start of a one-page read mapping just made, of a page the pager supplied.
            let b = unsafe { core::ptr::read_volatile(at as *const u8) };
            ensure_eq!(b, 0x5a, "{what}: {name} shows the supplied page");
            ok(sys::process_unmap(me()?, at), "unmap")?;
        }
        for h in [cc, c, f, v, pager, ch] {
            sys::handle_close(h);
        }
    }
    // (a plain VMO maps with the flag as without it: the flag asks for nothing it does not need)
    let p = vmo(1)?;
    for flags in [PF_R, PF_R | MW] {
        let at = ok(
            sys::process_map_anywhere(me()?, p, 0, 4096, flags),
            "map plain memory",
        )?
        .a1 as u64;
        ok(sys::process_unmap(me()?, at), "unmap")?;
    }
    sys::handle_close(p);
    Ok(())
}

/// A File is mapped only with MAY_WAIT, whatever backs it: over ordinary memory, a copy of it and a copy of the copy are refused without it and map with it, the VMO under it maps as ever, a handle without MAP is
/// refused for its rights first, and a refusal changes nothing (the file's holders are the same after it).
pub fn a_file_over_ordinary_memory_is_mapped_only_with_may_wait() -> Outcome {
    let v = claimed_file(1, true, 100)?;
    let f = view(v)?;
    let c = ok(sys::file_copy(f, 0, 4096, 0, 0), "a copy")?.a1 as u64;
    let cc = ok(sys::file_copy(c, 0, 4096, 0, 0), "a copy of the copy")?.a1 as u64;
    let before = counts(v)?;
    for (name, h) in [("a File", f), ("a copy", c), ("a copy of the copy", cc)] {
        ensure_eq!(
            st(sys::process_map_anywhere(me()?, h, 0, 4096, PF_R)),
            Some(S::NotSupported),
            "{name} without MAY_WAIT"
        );
        ensure_eq!(
            st(sys::process_map(
                me()?,
                h,
                0x5c0_0000,
                0,
                4096,
                PF_R | rt::abi::map_flags::REPLACE
            )),
            Some(S::NotSupported),
            "{name} with REPLACE and without MAY_WAIT"
        );
    }
    ensure_eq!(counts(v)?, before, "a refusal counts nothing");
    for (name, h) in [("a File", f), ("a copy", c), ("a copy of the copy", cc)] {
        let at = ok(
            sys::process_map_anywhere(me()?, h, 0, 4096, PF_R | MW),
            "map with MAY_WAIT",
        )?
        .a1 as u64;
        ok(sys::process_unmap(me()?, at), name)?;
    }
    let at = ok(
        sys::process_map_anywhere(me()?, v, 0, 4096, PF_R),
        "the VMO under it maps with no flag",
    )?
    .a1 as u64;
    ok(sys::process_unmap(me()?, at), "unmap the VMO")?;
    // the rights come first: a File with no MAP is ACCESS_DENIED whether or not the flag is there
    let nomap = ok(
        sys::handle_duplicate(f, Rights::READ.0 | Rights::DUPLICATE.0),
        "a File without MAP",
    )?
    .a1 as u64;
    for flags in [PF_R, PF_R | MW] {
        ensure_eq!(
            st(sys::process_map_anywhere(me()?, nomap, 0, 4096, flags)),
            Some(S::AccessDenied),
            "a File with no MAP right"
        );
    }
    // (the flag is a bit of its own: a call with a bit that means nothing is still INVALID_ARGS)
    ensure_eq!(
        st(sys::process_map_anywhere(
            me()?,
            f,
            0,
            4096,
            PF_R | MW | (1 << 20)
        )),
        Some(S::InvalidArgs),
        "an unknown bit"
    );
    for h in [nomap, cc, c, f, v] {
        sys::handle_close(h);
    }
    Ok(())
}

/// What `object_get_info` says a VMO is: one row for every way to make one (the bits of `abi::info::vmo_info_flags`), and the PAGER bit of the FILE topic for a File over a pager's VMO and its copies.
pub fn the_vmo_topic_names_every_kind() -> Outcome {
    use rt::abi::info::vmo_info_flags as bit;
    use rt::abi::rights::VmoRights;
    let flags = |h: u64| -> Result<u64, Detail> { Ok(vmo_info(h)?.flags) };
    let mut rows: Vec<(&str, u64, u64)> = Vec::new();
    let plain = vmo(1)?;
    rows.push(("vmo_create", flags(plain)?, 0));
    let resizable = ok(
        sys::vmo_create_flags(1, 0, rt::abi::vmo_flags::RESIZABLE),
        "resizable",
    )?
    .a1 as u64;
    rows.push(("RESIZABLE", flags(resizable)?, bit::RESIZABLE));
    let reserve = ok(
        sys::vmo_create_flags(1, 0, rt::abi::vmo_flags::RESERVE),
        "reserve",
    )?
    .a1 as u64;
    rows.push(("RESERVE", flags(reserve)?, bit::RESERVE));
    let large = ok(
        sys::vmo_create_bytes(
            rt::abi::vmo_flags::LARGE_BLOCK_BYTES,
            0,
            rt::abi::vmo_flags::LARGE,
        ),
        "a LARGE VMO",
    )?
    .a1 as u64;
    rows.push(("LARGE", flags(large)?, bit::LARGE));
    // a child of every kind
    let writable = ok(
        sys::vmo_create_child(plain, 0, 4096, 0, rt::abi::child_flags::PRIVATE),
        "a private child",
    )?
    .a1 as u64;
    rows.push(("a PRIVATE child", flags(writable)?, bit::CHILD));
    let snap = ok(
        sys::vmo_create_child(plain, 0, 4096, 0, rt::abi::child_flags::SNAPSHOT),
        "a snapshot child",
    )?
    .a1 as u64;
    rows.push(("a SNAPSHOT child", flags(snap)?, bit::CHILD));
    // (the source of a SNAPSHOT hangs under a hidden node and is not a child)
    rows.push(("the source of a SNAPSHOT", flags(plain)?, 0));
    let nowrite = ok(
        sys::handle_duplicate(
            plain,
            Rights::READ.0 | VmoRights::MAP.bits() | Rights::DUPLICATE.0,
        ),
        "a handle without WRITE",
    )?
    .a1 as u64;
    let ro = ok(
        sys::vmo_create_child(nowrite, 0, 4096, 0, rt::abi::child_flags::PRIVATE),
        "a child of a handle without WRITE",
    )?
    .a1 as u64;
    rows.push(("a read-only child", flags(ro)?, bit::CHILD | bit::READ_ONLY));
    let sealed = ok(
        sys::vmo_create_child(
            plain,
            0,
            4096,
            0,
            rt::abi::child_flags::PRIVATE | rt::abi::child_flags::WRITABLE,
        ),
        "a child to seal",
    )?
    .a1 as u64;
    ok(sys::vmo_seal(sealed), "seal")?;
    rows.push((
        "a sealed child",
        flags(sealed)?,
        bit::CHILD | bit::READ_ONLY,
    ));
    // the maker of a file
    let beside = file(1, false, 100)?;
    let maker = ok(sys::vmo_create_maker(beside, 0), "vmo_create_maker")?.a1 as u64;
    rows.push(("vmo_create_maker", flags(maker)?, bit::MAKER));
    rows.push(("the plain handle beside it", flags(beside)?, 0));
    // (MAKER is the handle's object, not the memory's: a duplicate of the maker's handle is the maker's too, and the other handle on the memory is not)
    let maker_dup = ok(
        sys::handle_duplicate(maker, Rights::SAME.0),
        "a duplicate of the maker",
    )?
    .a1 as u64;
    rows.push(("a duplicate of the maker", flags(maker_dup)?, bit::MAKER));
    // pagers' VMOs
    let (p1, _c1, fv) = one_page_pager_vmo(0)?;
    rows.push((
        "a pager's VMO",
        flags(fv)?,
        bit::PAGER | bit::MAKER | bit::GRANT_LIMITED,
    ));
    let r = ok(sys::pager_create(), "pager_create")?;
    let (p3, _c3) = (r.a1 as u64, r.a2 as u64);
    let tv = ok(
        sys::pager_create_vmo(p3, FP_KEY, FP_PAGE, rt::abi::vmo_flags::WRITER_PAYS),
        "a pager's VMO with WRITER_PAYS",
    )?
    .a1 as u64;
    rows.push((
        "a pager's VMO with WRITER_PAYS",
        flags(tv)?,
        bit::PAGER | bit::MAKER | bit::GRANT_LIMITED | bit::WRITER_PAYS,
    ));
    // a pager that allows the growth of an ordinary VMO
    let grown = ok(
        sys::vmo_create_flags(1, 0, rt::abi::vmo_flags::RESIZABLE),
        "a resizable VMO",
    )?
    .a1 as u64;
    ok(
        sys::pager_attach_grants(p3, grown, 5),
        "pager_attach_grants",
    )?;
    rows.push((
        "pager_attach_grants",
        flags(grown)?,
        bit::RESIZABLE | bit::GRANT_LIMITED,
    ));
    // device memory and a DMA buffer
    let res = ok(rt::roots::resource(), "root resource")?.a1 as u64;
    let phys = ok(
        sys::vmo_create_physical_in(res, RTC_PA, 4096, 0),
        "vmo_create_physical",
    )?
    .a1 as u64;
    rows.push(("vmo_create_physical", flags(phys)?, bit::PHYSICAL));
    let dma = ok(sys::vmo_create_dma_in(res, 1, 0), "vmo_create_dma_in")?.a1 as u64;
    rows.push(("vmo_create_dma_in", flags(dma)?, bit::DMA));
    for (what, got, want) in &rows {
        ensure_eq!(*got, *want, "the VMO topic's flags of {what}");
    }
    // the bits that are DSC4's are never set here
    ensure!(
        rows.iter().all(|(_, got, _)| got >> 32 == 0),
        "no bit above 31: the seals' room is empty"
    );
    // the FILE topic: a File over a pager's VMO and its copies say PAGER; over ordinary memory they do not
    let ff = view(fv)?;
    let fc = ok(sys::file_copy(ff, 0, 4096, 0, 0), "a copy")?.a1 as u64;
    ensure_eq!(
        file_info(ff)?.flags,
        rt::abi::info::file_flags::PAGER,
        "a File over a pager's VMO"
    );
    ensure_eq!(
        file_info(fc)?.flags,
        rt::abi::info::file_flags::PAGER | rt::abi::info::file_flags::COPY,
        "and its copy"
    );
    let ordinary = view(maker)?;
    let oc = ok(sys::file_copy(ordinary, 0, 4096, 0, 0), "a copy")?.a1 as u64;
    ensure_eq!(file_info(ordinary)?.flags, 0, "a File over ordinary memory");
    ensure_eq!(
        file_info(oc)?.flags,
        rt::abi::info::file_flags::COPY,
        "and its copy"
    );
    for h in [
        oc, ordinary, fc, ff, dma, maker_dup, large, beside, phys, grown, tv, fv, maker, sealed,
        ro, nowrite, snap, writable, reserve, resizable, plain, p1, p3,
    ] {
        sys::handle_close(h);
    }
    Ok(())
}

// ---- STR26 (OD451): a stream transfer holds nothing while it waits for a server, and a write gets leave for the whole of itself before its first byte ----

const S26_KEY: u64 = 0x26;
const S26_PAGE: u64 = 4096;
/// Writers and readers the tests start at once.
const S26_N: usize = 5;

static S26_STREAM: [AtomicU64; S26_N] = [const { AtomicU64::new(0) }; S26_N];
static S26_BUF: [AtomicU64; S26_N] = [const { AtomicU64::new(0) }; S26_N];
static S26_LEN: [AtomicU64; S26_N] = [const { AtomicU64::new(0) }; S26_N];
/// How many calls of `S26_LEN` bytes the thread makes, one after the other.
static S26_CALLS: [AtomicU64; S26_N] = [const { AtomicU64::new(1) }; S26_N];
/// The first call's offset (`AT_SEEK` for the stream's own).
static S26_AT: [AtomicU64; S26_N] = [const { AtomicU64::new(0) }; S26_N];
static S26_STATUS: [AtomicU64; S26_N] = [const { AtomicU64::new(0) }; S26_N];
static S26_COUNT: [AtomicU64; S26_N] = [const { AtomicU64::new(0) }; S26_N];
static S26_DONE: [AtomicU32; S26_N] = [const { AtomicU32::new(0) }; S26_N];

/// Thread `i` makes `S26_CALLS[i]` calls of `stream_writev` of `S26_LEN[i]` bytes from `S26_BUF[i]` to `S26_STREAM[i]` (at `S26_AT[i]`), and leaves the status of the first that failed or was short, and the bytes moved.
extern "C" fn s26_writer(i: usize) -> ! {
    s26_transfer(i, true)
}

/// As [`s26_writer`], for `stream_readv`.
extern "C" fn s26_reader(i: usize) -> ! {
    s26_transfer(i, false)
}

fn s26_transfer(i: usize, write: bool) -> ! {
    let s = S26_STREAM[i].load(Ordering::SeqCst);
    let (buf, len) = (
        S26_BUF[i].load(Ordering::SeqCst),
        S26_LEN[i].load(Ordering::SeqCst),
    );
    let mut total = 0u64;
    let mut status = 0u64;
    for _ in 0..S26_CALLS[i].load(Ordering::SeqCst) {
        let r = sys::stream_xfer(
            s,
            write,
            buf as *mut u8,
            len as usize,
            S26_AT[i].load(Ordering::SeqCst),
        );
        if r.status != 0 {
            status = r.status as i64 as u64;
            break;
        }
        total += r.a1 as u64;
        if r.a1 as u64 != len {
            break;
        }
    }
    S26_COUNT[i].store(total, Ordering::SeqCst);
    S26_STATUS[i].store(status, Ordering::SeqCst);
    S26_DONE[i].store(1, Ordering::SeqCst);
    sys::thread_exit(0)
}

/// Make thread slot `i` ready: its stream, `bytes` bytes of `fill` to move at `at`, `calls` times.
fn s26_arm(
    i: usize,
    s: u64,
    (bytes, fill): (u64, u8),
    (at, calls): (u64, u64),
) -> Result<(), Detail> {
    S26_STREAM[i].store(s, Ordering::SeqCst);
    S26_BUF[i].store(buf_map(bytes, fill)? as u64, Ordering::SeqCst);
    S26_LEN[i].store(bytes, Ordering::SeqCst);
    S26_AT[i].store(at, Ordering::SeqCst);
    S26_CALLS[i].store(calls, Ordering::SeqCst);
    S26_STATUS[i].store(0, Ordering::SeqCst);
    S26_COUNT[i].store(0, Ordering::SeqCst);
    S26_DONE[i].store(0, Ordering::SeqCst);
    Ok(())
}

/// A file of 16 pages, resizable, with content size `content`, whose growth a pager allows: (pager, request channel, VMO).
fn s26_file(content: u64) -> Result<(u64, u64, u64), Detail> {
    let v = file(16, true, content)?;
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    ok(
        sys::pager_attach_grants(pager, v, S26_KEY),
        "pager_attach_grants",
    )?;
    Ok((pager, ch, v))
}

/// A client's append stream over `v` (STR20: made from a File, so the grants bind it).
fn s26_client(v: u64) -> Result<u64, Detail> {
    let f = view(v)?;
    let s = stream(f, ast::WRITE | ast::APPEND)?;
    sys::handle_close(f);
    Ok(s)
}

/// The file's bytes from the start, read through the server's own stream.
fn s26_bytes(v: u64) -> Result<Vec<u8>, Detail> {
    let r = stream(v, ast::READ)?;
    let n = end_of(r)? as usize;
    let got = read_all(r, n)?;
    sys::handle_close(r);
    Ok(got)
}

/// An append that waits for the pager's leave holds nothing: the file's append hold is free, so another append that lies inside the limit finishes while the first waits. When the leave comes the first writes
/// whole, after the second, at the end as it is then. (Watched failing against the kernel before STR26: the second append waited behind the first.)
pub fn an_append_waiting_for_its_grant_holds_up_nobody() -> Outcome {
    let (pager, ch, v) = s26_file(0)?;
    ok(sys::pager_grant(pager, v, 0, S26_PAGE), "the first page")?;
    let (a, b) = (s26_client(v)?, s26_client(v)?);
    s26_arm(0, a, (2 * S26_PAGE, 0xAA), (0, 1))?;
    s26_arm(1, b, (100, 0xBB), (0, 1))?;
    let t0 = new_thread(s26_writer, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (S26_KEY, S26_PAGE, S26_PAGE, rt::abi::pager::GRANT),
        "the first append asks for the page past the limit"
    );
    ensure_eq!(S26_DONE[0].load(Ordering::SeqCst), 0, "and waits");
    let t1 = new_thread(s26_writer, 1)?;
    wait_signal(
        t1,
        sig::TERMINATED,
        3000,
        "an append inside the limit finishes while another waits for its grant",
    )?;
    sys::handle_close(t1);
    ensure_eq!(
        (
            S26_STATUS[1].load(Ordering::SeqCst),
            S26_COUNT[1].load(Ordering::SeqCst)
        ),
        (0, 100),
        "the second append"
    );
    ensure_eq!(
        S26_DONE[0].load(Ordering::SeqCst),
        0,
        "the first still waits"
    );
    ensure_eq!(end_of(a)?, 100, "and has written nothing");
    ok(
        sys::pager_grant(pager, v, S26_PAGE, 2 * S26_PAGE),
        "the rest",
    )?;
    wait_signal(t0, sig::TERMINATED, 3000, "the first append ends")?;
    sys::handle_close(t0);
    ensure_eq!(
        (
            S26_STATUS[0].load(Ordering::SeqCst),
            S26_COUNT[0].load(Ordering::SeqCst)
        ),
        (0, 2 * S26_PAGE),
        "the first append wrote whole"
    );
    let got = s26_bytes(v)?;
    ensure_eq!(got.len() as u64, 100 + 2 * S26_PAGE, "the file's size");
    ensure!(
        got[..100].iter().all(|&x| x == 0xBB) && got[100..].iter().all(|&x| x == 0xAA),
        "the second append, then the first whole"
    );
    for h in [a, b, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

const S26_RECORD: u64 = 64;

/// A 1 MiB append whose leave ends in the middle of it asks for the rest **before its first byte** and holds nothing meanwhile: records appended by another writer finish, none lands inside the large one, and when the
/// leave comes the large append is written in one piece. (Watched failing before STR26: the large append wrote its first 512 KiB, then waited holding the hold, with the file already 512 KiB long and the records
/// waiting. The mutation check, a look at the first chunk only, is in the PR.)
pub fn a_large_append_that_needs_a_grant_is_one_piece() -> Outcome {
    const MIB: u64 = 1 << 20;
    let (pager, ch, v) = s26_file(0)?;
    ok(sys::pager_grant(pager, v, 0, MIB / 2), "half a MiB")?;
    let (big, small) = (s26_client(v)?, s26_client(v)?);
    s26_arm(0, big, (MIB, 0xAA), (0, 1))?;
    s26_arm(1, small, (S26_RECORD, 0xBB), (0, 20))?;
    let t0 = new_thread(s26_writer, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (S26_KEY, MIB / 2, MIB / 2, rt::abi::pager::GRANT),
        "the large append asks for the rest of the whole write"
    );
    let mirror = s26_bytes(v)?;
    ensure_eq!(
        mirror.len(),
        0,
        "and has written nothing, though half of it fits"
    );
    let t1 = new_thread(s26_writer, 1)?;
    wait_signal(
        t1,
        sig::TERMINATED,
        5000,
        "twenty records are appended while the large append waits",
    )?;
    sys::handle_close(t1);
    ensure_eq!(
        (
            S26_STATUS[1].load(Ordering::SeqCst),
            S26_COUNT[1].load(Ordering::SeqCst)
        ),
        (0, 20 * S26_RECORD),
        "all twenty records"
    );
    ensure_eq!(
        S26_DONE[0].load(Ordering::SeqCst),
        0,
        "the large append waits"
    );
    ok(sys::pager_grant(pager, v, MIB / 2, MIB), "the rest")?;
    wait_signal(t0, sig::TERMINATED, 20_000, "the large append ends")?;
    sys::handle_close(t0);
    ensure_eq!(
        (
            S26_STATUS[0].load(Ordering::SeqCst),
            S26_COUNT[0].load(Ordering::SeqCst)
        ),
        (0, MIB),
        "the whole of it"
    );
    let got = s26_bytes(v)?;
    ensure_eq!(got.len() as u64, MIB + 20 * S26_RECORD, "the file's size");
    let cut = (20 * S26_RECORD) as usize;
    ensure!(
        got[..cut].iter().all(|&x| x == 0xBB),
        "the records come first, whole"
    );
    ensure!(
        got[cut..].iter().all(|&x| x == 0xAA),
        "and the large append is one piece after them"
    );
    for h in [big, small, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A large append among many small ones finishes: three writers append 100 records each while a 1 MiB append needs leave, and a server that grants what is asked and a step more answers every request. Every record is whole, the
/// large append is one piece, and it finishes (the fairness note of the ticket: a writer that waits can be overtaken, and each time somebody's write finished).
pub fn a_large_append_among_many_small_ones_finishes() -> Outcome {
    const MIB: u64 = 1 << 20;
    const STEP: u64 = 64 * 1024;
    let (pager, ch, v) = s26_file(0)?;
    let big = s26_client(v)?;
    s26_arm(0, big, (MIB, 0xAA), (0, 1))?;
    let mut small = [0u64; 3];
    for (k, s) in small.iter_mut().enumerate() {
        *s = s26_client(v)?;
        s26_arm(1 + k, *s, (S26_RECORD, 1 + k as u8), (0, 100))?;
    }
    let mut ts = vec![new_thread(s26_writer, 0)?];
    for k in 0..3 {
        ts.push(new_thread(s26_writer, 1 + k)?);
    }
    let deadline = sys::clock_get() + 60_000;
    while (0..4).any(|i| S26_DONE[i].load(Ordering::SeqCst) == 0) {
        ensure!(sys::clock_get() < deadline, "the writers finish");
        if request_waiting(ch, 50) {
            let Some((_, off, len, kind)) = pager_request_asking(ch)? else {
                continue;
            };
            ensure_eq!(kind, rt::abi::pager::GRANT, "only grants are asked");
            // (a server that grants what is asked and a step more: `pager_grant` never covers a gap, so from the limit or below it)
            let at = off.min(vmo_info(v)?.limit);
            let r = sys::pager_grant(pager, v, at, off + len + STEP - at);
            ensure!(r.status == 0, "the grant");
        }
    }
    for t in ts {
        wait_signal(t, sig::TERMINATED, 5000, "a writer ended")?;
        sys::handle_close(t);
    }
    ensure_eq!(
        (
            S26_STATUS[0].load(Ordering::SeqCst),
            S26_COUNT[0].load(Ordering::SeqCst)
        ),
        (0, MIB),
        "the large append wrote all of itself"
    );
    for k in 0..3 {
        ensure_eq!(
            (
                S26_STATUS[1 + k].load(Ordering::SeqCst),
                S26_COUNT[1 + k].load(Ordering::SeqCst)
            ),
            (0, 100 * S26_RECORD),
            "a small writer"
        );
    }
    let got = s26_bytes(v)?;
    ensure_eq!(got.len() as u64, MIB + 300 * S26_RECORD, "the file's size");
    let (mut at, mut big_runs, mut recs) = (0usize, 0, [0u32; 3]);
    while at < got.len() {
        if got[at] == 0xAA {
            ensure!(
                got.len() - at >= MIB as usize
                    && got[at..at + MIB as usize].iter().all(|&x| x == 0xAA),
                "the large append is one piece"
            );
            at += MIB as usize;
            big_runs += 1;
        } else {
            let rec = &got[at..at + S26_RECORD as usize];
            ensure!(
                (1..=3).contains(&rec[0]) && rec.iter().all(|&x| x == rec[0]),
                "a record is whole"
            );
            recs[rec[0] as usize - 1] += 1;
            at += S26_RECORD as usize;
        }
    }
    ensure_eq!((big_runs, recs), (1, [100, 100, 100]), "every piece once");
    for h in [big, small[0], small[1], small[2], v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A read at the stream's offset that waits for a page of the file does not hold the offset: another read of the same stream, which the pager does not owe a page for, finishes meanwhile. (Watched failing before STR26: the second
/// read waited for the seek hold the first kept while the page was fetched.)
pub fn a_reader_waiting_for_the_disk_does_not_hold_the_offset() -> Outcome {
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    let v = ok(
        sys::pager_create_vmo(pager, 0x27, 2 * S26_PAGE, 0),
        "a pager's VMO",
    )?
    .a1 as u64;
    fp_supply(pager, v, 0, 0x11)?;
    let s = stream(v, ast::READ)?;
    ok(
        sys::stream_seek(s, ast::SEEK_SET, S26_PAGE as i64),
        "to page 1",
    )?;
    s26_arm(0, s, (100, 0), (AT, 1))?;
    s26_arm(1, s, (100, 0), (AT, 1))?;
    let t0 = new_thread(s26_reader, 0)?;
    let (_, off, _, kind) = pager_request(ch)?;
    ensure_eq!(
        (off, kind),
        (S26_PAGE, rt::abi::pager::READ),
        "the first read asks for page 1"
    );
    ensure_eq!(S26_DONE[0].load(Ordering::SeqCst), 0, "and waits for it");
    // (the stream's offset goes back to page 0, which is there)
    ok(sys::stream_seek(s, ast::SEEK_SET, 0), "back to page 0")?;
    let t1 = new_thread(s26_reader, 1)?;
    wait_signal(
        t1,
        sig::TERMINATED,
        3000,
        "a read of a page that is there finishes while another waits for the disk",
    )?;
    sys::handle_close(t1);
    ensure_eq!(
        (
            S26_STATUS[1].load(Ordering::SeqCst),
            S26_COUNT[1].load(Ordering::SeqCst)
        ),
        (0, 100),
        "the second read"
    );
    // SAFETY: the buffer was mapped for 100 bytes by `s26_arm`, and its reader has ended.
    let b =
        unsafe { core::slice::from_raw_parts(S26_BUF[1].load(Ordering::SeqCst) as *const u8, 100) };
    ensure!(b.iter().all(|&x| x == 0x11), "of page 0's bytes");
    ensure_eq!(
        S26_DONE[0].load(Ordering::SeqCst),
        0,
        "the first still waits"
    );
    fp_supply(pager, v, 1, 0x22)?;
    wait_signal(t0, sig::TERMINATED, 3000, "the first read ends")?;
    sys::handle_close(t0);
    ensure_eq!(
        S26_STATUS[0].load(Ordering::SeqCst),
        0,
        "the first read is OK"
    );
    ensure_eq!(S26_COUNT[0].load(Ordering::SeqCst), 100, "and whole");
    for h in [s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// The request for leave says who asks: a stream write's has 0 in its fifth word, a mapped store's, whose page is not granted (a pager's file), has 1.
pub fn a_request_for_leave_says_whether_a_fault_or_a_write_asked() -> Outcome {
    let (pager, ch, v) = s26_file(0)?;
    let a = s26_client(v)?;
    s26_arm(0, a, (S26_PAGE, 0xCC), (0, 1))?;
    let t0 = new_thread(s26_writer, 0)?;
    let mut b = [0u8; 40];
    let r = sys::object_wait(ch, sig::READABLE, sys::clock_get() + 1000);
    ensure_eq!(r.status, 0, "a request arrives");
    ok(
        sys::channel_read(ch, b.as_mut_ptr(), 40, core::ptr::null_mut(), 0),
        "read it",
    )?;
    let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
    ensure_eq!(
        (w(3), w(4)),
        (rt::abi::pager::GRANT, 0),
        "a stream write asked: 0"
    );
    ok(sys::pager_grant(pager, v, 0, S26_PAGE), "grant")?;
    wait_signal(t0, sig::TERMINATED, 3000, "the write ends")?;
    sys::handle_close(t0);
    for h in [a, v, pager, ch] {
        sys::handle_close(h);
    }
    // (a mapped store to a page the server has not granted: a fault asks)
    let me = me()?;
    let (pager, ch, v) = trap_file()?;
    let vw = view(v)?;
    ensure_eq!(
        st(sys::process_map(
            me,
            vw,
            TD_MAP,
            0,
            4 * TD_PAGE,
            PF_R | PF_W | MW
        )),
        Some(S::Ok),
        "map the view"
    );
    TD_ADDR.store(TD_MAP + TD_PAGE + 8, Ordering::SeqCst);
    TD_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(td_storer, 0)?;
    let mut b = [0u8; 40];
    let r = sys::object_wait(ch, sig::READABLE, sys::clock_get() + 1000);
    ensure_eq!(r.status, 0, "a request arrives for the store");
    ok(
        sys::channel_read(ch, b.as_mut_ptr(), 40, core::ptr::null_mut(), 0),
        "read it",
    )?;
    let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
    ensure_eq!((w(3), w(4)), (rt::abi::pager::GRANT, 1), "a fault asked: 1");
    ok(sys::pager_grant(pager, v, TD_PAGE, TD_PAGE), "grant")?;
    wait_signal(t, sig::TERMINATED, 3000, "the store ends")?;
    sys::handle_close(t);
    ensure_eq!(
        st(sys::process_unmap_range(me, TD_MAP, 4 * TD_PAGE)),
        Some(S::Ok),
        "unmap"
    );
    for h in [vw, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A write larger than a chunk to a pager's file is looked at whole, a leaf of the grant bits at a time: with the first 18 pages granted and a write of 20 pages (80 KiB, so two chunks), the first page without leave is
/// found before any byte is written: the request is for pages 18 to 20, and no page is dirty while it waits. (Before STR26 the first chunk was written and the call waited at the second, holding the hold.)
pub fn a_write_to_a_trapped_file_is_looked_at_whole_before_its_first_byte() -> Outcome {
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    let v = ok(
        sys::pager_create_vmo(pager, 0x29, 32 * S26_PAGE, 0),
        "a trapped file",
    )?
    .a1 as u64;
    for p in 0..32 {
        fp_supply(pager, v, p, 0x11)?;
    }
    let f = view(v)?;
    let s = stream(f, ast::WRITE)?;
    sys::handle_close(f);
    ok(
        sys::pager_grant(pager, v, 0, 18 * S26_PAGE),
        "grant 18 pages",
    )?;
    s26_arm(0, s, (20 * S26_PAGE, 0xDD), (0, 1))?;
    let t = new_thread(s26_writer, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (0x29, 18 * S26_PAGE, 2 * S26_PAGE, rt::abi::pager::GRANT),
        "the first page without leave, to the end of the write"
    );
    ensure_eq!(S26_DONE[0].load(Ordering::SeqCst), 0, "the write waits");
    ensure_eq!(
        fp_dirty(pager, v, 32)?.2.len(),
        0,
        "and no page of it is dirty: it wrote nothing"
    );
    ok(
        sys::pager_grant(pager, v, 18 * S26_PAGE, 2 * S26_PAGE),
        "grant the rest",
    )?;
    wait_signal(t, sig::TERMINATED, 5000, "the write ends")?;
    sys::handle_close(t);
    ensure_eq!(
        (
            S26_STATUS[0].load(Ordering::SeqCst),
            S26_COUNT[0].load(Ordering::SeqCst)
        ),
        (0, 20 * S26_PAGE),
        "written whole"
    );
    ensure_eq!(
        fp_dirty(pager, v, 32)?.2,
        vec![(0, 20 * S26_PAGE)],
        "twenty dirty pages, in one run"
    );
    for h in [s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// The server's own stream write (a stream made from the VMO's handle: the server's side, which raises the limit with the length) ends the wait of a client that asked for leave over the same pages: the client
/// goes on with no `pager_grant`. Nothing holds the server's write out while the client waits (STR26), so the write itself is the wake (`grant_wake`). (Watched failing with the wake removed: the client waits for ever.)
pub fn a_servers_own_stream_write_ends_a_wait_for_a_grant() -> Outcome {
    let (pager, ch, v) = s26_file(0)?;
    let f = view(v)?;
    let c = stream(f, ast::WRITE)?;
    sys::handle_close(f);
    let srv = stream(v, ast::WRITE)?;
    s26_arm(0, c, (S26_PAGE, 0xCC), (0, 1))?;
    let t = new_thread(s26_writer, 0)?;
    let (key, off, len, kind) = pager_request(ch)?;
    ensure_eq!(
        (key, off, len, kind),
        (S26_KEY, 0, S26_PAGE, rt::abi::pager::GRANT),
        "the client asks for its page"
    );
    ensure_eq!(S26_DONE[0].load(Ordering::SeqCst), 0, "and waits");
    let buf = buf_map(2 * S26_PAGE, 0x55)?;
    let r = sys::stream_xfer(srv, true, buf, (2 * S26_PAGE) as usize, ast::AT_SEEK);
    ensure_eq!(
        (r.status, r.a1 as u64),
        (0, 2 * S26_PAGE),
        "the server's own write"
    );
    wait_signal(
        t,
        sig::TERMINATED,
        3000,
        "the server's write ends the client's wait with no pager_grant",
    )?;
    sys::handle_close(t);
    ensure_eq!(
        (
            S26_STATUS[0].load(Ordering::SeqCst),
            S26_COUNT[0].load(Ordering::SeqCst)
        ),
        (0, S26_PAGE),
        "the client's write"
    );
    let got = s26_bytes(v)?;
    ensure_eq!(got.len() as u64, 2 * S26_PAGE, "the file");
    ensure!(
        got[..S26_PAGE as usize].iter().all(|&x| x == 0xCC)
            && got[S26_PAGE as usize..].iter().all(|&x| x == 0x55),
        "the client's page over the server's"
    );
    for h in [c, srv, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// A write that holds neither hold (an explicit offset inside the content size) and whose page 1 loses its grant while it waits for the contents of the pages asks for the grant **as a stream write**
/// (the fifth word 0, not a fault's 1) and keeps a refusal: it writes what the granted page holds and ends short (STR26, review F1). **Not watched failing**: the look at the grant (`grant_gate`) and the
/// check that finds a page ungranted in the plan's section (`trap_wants`) are one section, so a revoke cannot come between them and the write's own wait for a grant is always `Wrote::Grant`; the one
/// path that made the request with a fault's word, a grant need met by `chunk_round` with no hold, is closed anyway (`wait_need` hands every need for a grant back to `page_blocked`), and this test
/// pins the answer the reviewer asked for on the path a revoke can reach. It did fail once, on something else: a write that holds no hold waited for the pages' contents *in place* inside `chunk_round`, and the
/// writer thread's kernel stack reached 8264 bytes (budget 8192, `kernel_stack_budget`); every wait for a server's page in a chunk is now the call's, made a few frames up (`wait_need_as`).
pub fn a_grant_taken_back_while_a_write_waits_for_pages_is_asked_as_a_write_and_a_refusal_ends_it_short(
) -> Outcome {
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    let v = ok(
        sys::pager_create_vmo(pager, 0x2f, 4 * S26_PAGE, 0),
        "a trapped file",
    )?
    .a1 as u64;
    ok(
        sys::pager_grant(pager, v, 0, 2 * S26_PAGE),
        "grant pages 0 and 1",
    )?;
    // (the content size covers the write: it takes no append hold, and so holds nothing while it waits)
    ok(
        sys::vmo_set_content_size(v, 4 * S26_PAGE),
        "the content size",
    )?;
    let f = view(v)?;
    let s = stream(f, ast::WRITE)?;
    sys::handle_close(f);
    // (100 bytes across the end of page 0: 50 in page 0, 50 in page 1; neither page is there yet)
    s26_arm(0, s, (100, 0xEE), (S26_PAGE - 50, 1))?;
    let t = new_thread(s26_writer, 0)?;
    let mut revoked = false;
    let mut word = None;
    for _ in 0..8 {
        let mut b = [0u8; 40];
        let r = sys::object_wait(ch, sig::READABLE, sys::clock_get() + 1000);
        ensure_eq!(r.status, 0, "a request arrives");
        ok(
            sys::channel_read(ch, b.as_mut_ptr(), 40, core::ptr::null_mut(), 0),
            "read it",
        )?;
        let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
        if w(3) == rt::abi::pager::GRANT {
            // (a notice asks nothing: skipped)
            if !rt::abi::pager::asks_for_grant(w(3), w(4)) {
                continue;
            }
            word = Some((w(1), w(2), w(4)));
            break;
        }
        if !revoked {
            ok(
                sys::pager_revoke(pager, v, S26_PAGE, S26_PAGE),
                "take page 1's grant back",
            )?;
            revoked = true;
        }
        for p in w(1) / S26_PAGE..(w(1) + w(2)).div_ceil(S26_PAGE) {
            fp_supply(pager, v, p, 0x11)?;
        }
    }
    ensure!(revoked, "the write asked for the contents of its pages");
    let Some((off, len, who)) = word else {
        return Err(detail("the write never asked for the grant"));
    };
    ensure_eq!(off, S26_PAGE, "it asks for page 1");
    ensure_eq!(who, 0, "as a stream write: the fifth word is 0");
    ok(
        sys::pager_fail_grant(pager, v, off, len, S::Quota as i32),
        "refuse it",
    )?;
    wait_signal(t, sig::TERMINATED, 3000, "the write ends")?;
    sys::handle_close(t);
    ensure_eq!(
        (
            S26_STATUS[0].load(Ordering::SeqCst),
            S26_COUNT[0].load(Ordering::SeqCst)
        ),
        (0, 50),
        "the write wrote what page 0 holds and ended short"
    );
    for h in [s, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

/// OD445 (finding F5 of `docs/records/ipc-vmo-review-2026-12-21.md`; a measurement, **it sets no bar**): bytes a second of a cached stream read of 4 MiB in pieces of 64 KiB, against a plain copy of the same memory
/// (a mapping of the VMO read by `copy_nonoverlapping`), in this boot's own kernel. A stream read goes through a kernel buffer that is zeroed twice (`kernel/src/user/stream.rs`, `kernel/src/heap.rs`); the
/// figures are printed so that D22 has them. Fails only if the bytes read are not the bytes there.
pub fn a_cached_stream_read_is_measured_against_a_plain_copy() -> Outcome {
    const BYTES: usize = 4 << 20;
    const PIECE: usize = 64 << 10;
    let v = file(BYTES as u64 / 4096, false, BYTES as u64)?;
    let src = ok(
        sys::process_map_anywhere(me()?, v, 0, BYTES as u64, PF_R | PF_W),
        "map the file",
    )?
    .a1 as usize as *mut u8;
    // SAFETY: `src` is a read-write mapping of `BYTES` bytes made just above.
    unsafe {
        for i in 0..BYTES {
            src.add(i).write((i * 7 + i / 251) as u8);
        }
    }
    let dst = buf_map(BYTES as u64, 0)?;
    let s = stream(v, ast::READ)?;
    // (warm: every page is committed and mapped before the clock starts, for both)
    let mut best_stream = u64::MAX;
    let mut best_copy = u64::MAX;
    for _ in 0..5 {
        let t0 = sys::clock_ns();
        let mut at = 0;
        while at < BYTES {
            let r = sys::stream_xfer(s, false, unsafe { dst.add(at) }, PIECE, at as u64);
            ensure_eq!(r.status, 0, "stream_readv");
            ensure_eq!(r.a1, PIECE, "the whole piece");
            at += PIECE;
        }
        best_stream = best_stream.min(sys::clock_ns() - t0);
        // SAFETY: both are mappings of `BYTES` bytes; `src` was filled above and `dst` is the caller's own buffer.
        let ok_bytes = unsafe {
            core::slice::from_raw_parts(dst, BYTES) == core::slice::from_raw_parts(src, BYTES)
        };
        ensure!(ok_bytes, "the stream read the file's bytes");
        let t1 = sys::clock_ns();
        let mut at = 0;
        while at < BYTES {
            // SAFETY: both ranges lie inside the two mappings.
            unsafe { core::ptr::copy_nonoverlapping(src.add(at), dst.add(at), PIECE) };
            at += PIECE;
        }
        best_copy = best_copy.min(sys::clock_ns() - t1);
    }
    let mbs = |ns: u64| (BYTES as u64 * 1000) / ns.max(1);
    println!(
        "OD445 cached read of 4 MiB in 64 KiB pieces: stream_readv {} MB/s ({} us), plain copy of the same memory {} MB/s ({} us), stream takes {}% of the copy's time",
        mbs(best_stream),
        best_stream / 1000,
        mbs(best_copy),
        best_copy / 1000,
        best_stream * 100 / best_copy.max(1)
    );
    sys::debug_write(
        alloc::format!(
            "OD445 cached read of 4 MiB in 64 KiB pieces: stream_readv {} MB/s ({} us), plain copy {} MB/s ({} us)\n",
            mbs(best_stream),
            best_stream / 1000,
            mbs(best_copy),
            best_copy / 1000
        )
        .as_bytes(),
    );
    sys::handle_close(s);
    sys::handle_close(v);
    Ok(())
}

/// The fifth word of the request at the head of `ch` (1: a fault's, 0: a call's), after checking its kind and offset.
fn grant_word(ch: u64, offset: u64) -> Result<u64, Detail> {
    let mut b = [0u8; 40];
    let w = |b: &[u8; 40], i: usize| {
        u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]))
    };
    // (a WRITEBACK hint, sent when a page goes dirty, may come between: it is not what is looked at here, and is read past)
    loop {
        let r = sys::object_wait(ch, sig::READABLE, sys::clock_get() + 2000);
        ensure_eq!(r.status, 0, "a request arrives");
        let r = ok(
            sys::channel_read(ch, b.as_mut_ptr(), 40, core::ptr::null_mut(), 0),
            "read the request",
        )?;
        ensure_eq!(r.a1, 40, "40 bytes");
        if w(&b, 3) != rt::abi::pager::WRITEBACK {
            break;
        }
    }
    let w = |i: usize| w(&b, i);
    ensure_eq!(
        (w(1), w(3)),
        (offset, rt::abi::pager::GRANT),
        "a GRANT request for the page"
    );
    Ok(w(4))
}

/// STR10, B3, end to end: a refusal for the server's budget (`BUDGET`) ends the **stream write** that waits for a page and never the **mapped store** that waits for it too. A store makes the request (word
/// 1), a write joins it (a second request, word 0); the server refuses that one with BUDGET: the write ends with BUDGET, the store is still waiting, no exception is raised, and the page is asked for
/// again with word 1; a grant lets the store through. A store alone whose request (word 1) is refused for the budget waits on as well: nothing is asked again and no exception comes.
pub fn a_budget_refusal_ends_the_write_and_never_the_mapped_store_that_waits_for_the_same_page(
) -> Outcome {
    let me = me()?;
    let (pager, ch, v) = trap_file()?;
    let vw = view(v)?;
    let s = stream(vw, ast::WRITE)?;
    ensure_eq!(
        st(sys::process_map(
            me,
            vw,
            TD_MAP,
            0,
            4 * TD_PAGE,
            PF_R | PF_W | MW
        )),
        Some(S::Ok),
        "map the view"
    );
    let ech = ok(sys::process_exception_channel(me), "the exception channel")?.a1 as u64;
    TD_ADDR.store(TD_MAP + TD_PAGE, Ordering::SeqCst);
    TD_DONE.store(0, Ordering::SeqCst);
    let store = new_thread(td_storer, 0)?;
    ensure_eq!(grant_word(ch, TD_PAGE)?, 1, "a store asks as a fault");
    FP_OFF.store(TD_PAGE, Ordering::SeqCst);
    FP_S.store(s, Ordering::SeqCst);
    FP_BUF.store(buf_map(100, 0x5a)? as u64, Ordering::SeqCst);
    FP_LEN.store(100, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    let write = new_thread(fp_writer, 0)?;
    ensure_eq!(
        grant_word(ch, TD_PAGE)?,
        0,
        "a write that joined asks again, as a call"
    );
    ok(
        sys::pager_fail_grant(pager, v, TD_PAGE, TD_PAGE, S::Budget as i32),
        "refuse for the budget",
    )?;
    wait_signal(write, sig::TERMINATED, 2000, "the write ends")?;
    sys::handle_close(write);
    ensure_eq!(
        FP_STATUS.load(Ordering::SeqCst),
        S::Budget.code() as i64 as u64,
        "with the server's status"
    );
    ensure_eq!(TD_DONE.load(Ordering::SeqCst), 0, "the store waits on");
    ensure!(!request_waiting(ech, 50), "and no exception was raised");
    ensure_eq!(
        grant_word(ch, TD_PAGE)?,
        1,
        "the page is asked for again, as a fault's"
    );
    ok(sys::pager_grant(pager, v, TD_PAGE, TD_PAGE), "grant it")?;
    wait_signal(store, sig::TERMINATED, 2000, "the store goes through")?;
    sys::handle_close(store);
    // a store alone, refused for the budget by a server that broke its promise: it waits, nothing is asked again
    TD_ADDR.store(TD_MAP + 2 * TD_PAGE, Ordering::SeqCst);
    TD_DONE.store(0, Ordering::SeqCst);
    let store = new_thread(td_storer, 0)?;
    ensure_eq!(grant_word(ch, 2 * TD_PAGE)?, 1, "a store asks as a fault");
    ok(
        sys::pager_fail_grant(pager, v, 2 * TD_PAGE, TD_PAGE, S::Budget as i32),
        "refuse it for the budget",
    )?;
    fp_no_request(
        ch,
        "after a refusal of a fault's own request for the budget",
    )?;
    ensure!(!request_waiting(ech, 50), "no exception was raised");
    ensure_eq!(TD_DONE.load(Ordering::SeqCst), 0, "the store waits on");
    ok(
        sys::pager_grant(pager, v, 2 * TD_PAGE, TD_PAGE),
        "grant it after all",
    )?;
    wait_signal(store, sig::TERMINATED, 2000, "the store goes through")?;
    sys::handle_close(store);
    sys::process_unmap_range(me, TD_MAP, 4 * TD_PAGE);
    for h in [ech, s, vw, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}

// ---- STR22: a pager's VMO is a file ----

/// STR22: every VMO `pager_create_vmo` makes is a file VMO whose only flag is WRITER_PAYS. The bits of the flags that went (1, 8 and 16: resizable, file and dirty trap), each alone, with WRITER_PAYS added, and an
/// unknown bit are INVALID_ARGS and leave nothing: the job's objects and pages are what they were. 0 and WRITER_PAYS make a file VMO (the largest size, the call's bytes as content size, the maker's handle).
pub fn a_pagers_vmo_is_always_a_file() -> Outcome {
    const GONE: [(&str, u64); 3] = [
        ("the resizable bit", 1),
        ("the old file bit", 8),
        ("the old dirty-trap bit", 16),
    ];
    let root = root_job()?;
    let server = wp_job(root, 64)?;
    let r = ok(sys::pager_create(), "pager_create")?;
    let (pager, ch) = (r.a1 as u64, r.a2 as u64);
    let wp = rt::abi::vmo_flags::WRITER_PAYS;
    let (objects, pages) = (objects_of(server)?, wp_pages(server)?);
    let mut flags = Vec::new();
    for (name, bit) in GONE {
        flags.push((name, bit));
        flags.push((name, bit | wp));
    }
    flags.push(("an unknown bit", 1 << 20));
    flags.push(("an unknown bit with WRITER_PAYS", (1 << 20) | wp));
    for (name, f) in flags {
        ensure_eq!(
            st(sys::pager_create_vmo_in(pager, FP_KEY, FP_PAGE, f, server)),
            Some(S::InvalidArgs),
            "{name} (flags {f:#x})"
        );
    }
    ensure_eq!(
        (objects_of(server)?, wp_pages(server)?),
        (objects, pages),
        "the refused calls made nothing"
    );
    for (what, f) in [("no flag", 0), ("WRITER_PAYS", wp)] {
        let v = ok(
            sys::pager_create_vmo_in(pager, FP_KEY, 3 * FP_PAGE + 5, f, server),
            what,
        )?
        .a1 as u64;
        ensure_eq!(
            sys::vmo_size(v).a1 as u64,
            1 << 38,
            "{what}: the largest size"
        );
        ensure_eq!(
            vmo_info(v)?.content_size,
            3 * FP_PAGE + 5,
            "{what}: the call's bytes are the content size"
        );
        ensure_eq!(
            st(sys::vmo_set_size(v, 4 * FP_PAGE)),
            Some(S::AccessDenied),
            "{what}: no call changes the size"
        );
        sys::handle_close(v);
    }
    for h in [pager, ch, server] {
        sys::handle_close(h);
    }
    Ok(())
}

/// STR22: the handle `pager_create_vmo` returns has no TRANSFER, nor has any duplicate of it, so no program can be sent a pager's VMO: `channel_write` and `channel_call` are ACCESS_DENIED for the handle and for a
/// duplicate, `handle_duplicate` and `handle_replace` cannot add the right, and nothing is queued. A File made from it can be sent, and so can a stream: what the server's clients are given.
pub fn a_pagers_vmo_cannot_be_sent() -> Outcome {
    let (pager, pch, v) = file_pager(FP_PAGE)?;
    let c = ok(sys::channel_create(), "channel_create")?;
    let (a, b) = (c.a1 as u64, c.a2 as u64);
    let dup = ok(
        sys::handle_duplicate(
            v,
            Rights::DUPLICATE.0 | Rights::READ.0 | Rights::WRITE.0 | Rights::INSPECT.0,
        ),
        "a duplicate",
    )?
    .a1 as u64;
    ensure_eq!(
        st(sys::handle_duplicate(
            v,
            Rights::DUPLICATE.0 | Rights::READ.0 | Rights::TRANSFER.0
        )),
        Some(S::AccessDenied),
        "a duplicate cannot add TRANSFER"
    );
    ensure_eq!(
        st(sys::handle_duplicate(
            dup,
            Rights::DUPLICATE.0 | Rights::TRANSFER.0
        )),
        Some(S::AccessDenied),
        "nor a duplicate of a duplicate"
    );
    ensure_eq!(
        st(sys::handle_replace(
            dup,
            Rights::READ.0 | Rights::TRANSFER.0
        )),
        Some(S::AccessDenied),
        "nor can a replace"
    );
    let mut req = [0u8; 8];
    for (what, h) in [("the handle", v), ("a duplicate", dup)] {
        ensure_eq!(
            st(sys::channel_write(a, b"x".as_ptr(), 1, &h, 1)),
            Some(S::AccessDenied),
            "channel_write of {what}"
        );
        let hs = [h];
        let mut rep = [0u8; 8];
        let args = rt::CallArgs {
            req_bytes: b"x".as_ptr() as u64,
            req_handles: hs.as_ptr() as u64,
            req_nbytes: 1,
            req_nhandles: 1,
            rep_bytes: rep.as_mut_ptr() as u64,
            rep_handles: 0,
            rep_max_bytes: 8,
            rep_max_handles: 0,
            deadline: 0,
        };
        ensure_eq!(
            st(sys::channel_call(a, &args)),
            Some(S::AccessDenied),
            "channel_call of {what}"
        );
    }
    ensure_eq!(
        st(sys::channel_read(
            b,
            req.as_mut_ptr(),
            8,
            core::ptr::null_mut(),
            0
        )),
        Some(S::ShouldWait),
        "nothing was queued by the refused sends"
    );
    // (the handles are still there: a refused send closes nothing)
    ensure_eq!(
        vmo_info(v)?.content_size,
        FP_PAGE,
        "the handle is still good"
    );
    ensure_eq!(
        vmo_info(dup)?.content_size,
        FP_PAGE,
        "and so is the duplicate"
    );
    // what the server gives its clients can be sent: a File over the VMO (from the maker's handle, which has no TRANSFER) and a stream
    let f = view(v)?;
    let s = stream(v, ast::READ)?;
    for (what, h) in [("a File", f), ("a stream", s)] {
        ok(sys::channel_write(a, b"x".as_ptr(), 1, &h, 1), what)?;
        let mut got = [0u64; 1];
        let r = ok(
            sys::channel_read(b, req.as_mut_ptr(), 8, got.as_mut_ptr(), 1),
            "receive it",
        )?;
        ensure_eq!(r.a2, 1, "{what} arrived");
        sys::handle_close(got[0]);
    }
    for h in [dup, a, b, v, pager, pch] {
        sys::handle_close(h);
    }
    Ok(())
}

static GRQ_STEP: AtomicU32 = AtomicU32::new(0);

/// One request at the head of `ch` as (offset, length, kind, fifth word), waited for 2 s.
fn grant_request_at(ch: u64) -> Result<(u64, u64, u64, u64), Detail> {
    let r = sys::object_wait(ch, sig::READABLE, sys::clock_get() + 2000);
    ensure_eq!(
        r.status,
        0,
        "a request arrives ({})",
        GRQ_STEP.load(Ordering::SeqCst)
    );
    let mut b = [0u8; 40];
    let r = ok(
        sys::channel_read(ch, b.as_mut_ptr(), 40, core::ptr::null_mut(), 0),
        "read the request",
    )?;
    ensure_eq!(r.a1, 40, "40 bytes");
    let w = |i: usize| u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
    Ok((w(1), w(2), w(3), w(4)))
}

/// T394 (`abi::pager::UNUSED`): **a stream write that a grant woke and that ends without storing tells the pager, once**; one that stores tells it nothing, and neither does one a `BUDGET` refusal ended.
/// A child (`crash` mode 88) writes through a stream of a trapped file whose pager is the test: (1) the pager grants, the write stores, and no further request comes; (2) the pager refuses for the
/// budget, and none comes; (3) the pager grants and the child is killed in the same moment: the next request is a GRANT with the fifth word 2 and the grant's range, and then there is no other.
pub fn a_write_that_a_grant_woke_and_that_ends_unstored_tells_the_pager() -> Outcome {
    let (pager, ch, v) = trap_file()?;
    let vw = view(v)?;
    let vw2 = view(v)?;
    let s = stream(vw, ast::WRITE)?;
    let (child, mine) = launch(88)?;
    child_ready(child, mine)?;
    // (the child is given `s`: a message moves a handle, and the thread of the later cases writes through this copy)
    let s_keep = ok(
        sys::handle_duplicate(s, Rights::SAME.0),
        "keep a copy of the stream",
    )?
    .a1 as u64;
    let hs = [vw2, s];
    ensure_eq!(
        st(sys::channel_write(mine, b"F".as_ptr(), 1, hs.as_ptr(), 2)),
        Some(S::Ok),
        "hand the child its file"
    );
    let ask = |mine: u64, at: u64| -> Result<(), Detail> {
        let mut msg = [0u8; 17];
        msg[0] = b'W';
        msg[1..9].copy_from_slice(&100u64.to_le_bytes());
        msg[9..17].copy_from_slice(&at.to_le_bytes());
        ensure_eq!(
            st(sys::channel_write(
                mine,
                msg.as_ptr(),
                17,
                core::ptr::null(),
                0
            )),
            Some(S::Ok),
            "ask the child to write"
        );
        Ok(())
    };
    let answer = |mine: u64| -> Result<i32, Detail> {
        wait_signal(mine, sig::READABLE, 5000, "the child's status")?;
        let mut status = [0u8; 4];
        ok(
            sys::channel_read(mine, status.as_mut_ptr(), 4, core::ptr::null_mut(), 0),
            "read the status",
        )?;
        writer_figures(mine)?;
        Ok(i32::from_le_bytes(status))
    };
    // (1) a grant, a store: nothing is told
    ask(mine, 0)?;
    GRQ_STEP.store(1, Ordering::SeqCst);
    let (off, len, kind, who) = grant_request_at(ch)?;
    ensure_eq!(
        (off, kind, who),
        (0, rt::abi::pager::GRANT, 0),
        "a write asks for its first page"
    );
    ok(sys::pager_grant(pager, v, off, len.max(TD_PAGE)), "grant")?;
    ensure_eq!(answer(mine)?, 0, "the write went through");
    fp_no_request(ch, "after a grant the write stored under")?;
    // (2) a refusal for the budget: nothing is told, the write answers BUDGET
    ask(mine, TD_PAGE)?;
    GRQ_STEP.store(2, Ordering::SeqCst);
    let (off, len, kind, _) = grant_request_at(ch)?;
    ensure_eq!(kind, rt::abi::pager::GRANT, "a request again");
    ok(
        sys::pager_fail_grant(pager, v, off, len.max(TD_PAGE), S::Budget as i32),
        "refuse for the budget",
    )?;
    // (the write ends with an error, not stored: the child asks a connection that is no file's for room, and the library gives up)
    ensure!(answer(mine)? != 0, "the write did not go through");
    fp_no_request(ch, "after a refusal for the budget")?;
    // (3) a grant and a kill: the pager is told once
    ask(mine, 2 * TD_PAGE)?;
    GRQ_STEP.store(3, Ordering::SeqCst);
    let (off, len, kind, _) = grant_request_at(ch)?;
    ensure_eq!(kind, rt::abi::pager::GRANT, "a request a third time");
    ensure_eq!(
        st(sys::process_kill(child, -5)),
        Some(S::Ok),
        "kill the writer"
    );
    ok(sys::pager_grant(pager, v, off, len.max(TD_PAGE)), "grant")?;
    wait_ended(child, 2000)?;
    GRQ_STEP.store(4, Ordering::SeqCst);
    let (noff, nlen, nkind, nwho) = grant_request_at(ch)?;
    ensure_eq!(
        (noff, nkind, nwho),
        (off, rt::abi::pager::GRANT, rt::abi::pager::UNUSED),
        "the pager is told the grant went unused"
    );
    ensure!(nlen >= TD_PAGE, "with the grant's range ({nlen} bytes)");
    fp_no_request(ch, "after the one notice")?;
    // (4) an interrupt in the wait: the pager still grants (the answer was on its way), and the notice follows the request on the same channel (B2)
    FP_S.store(s_keep, Ordering::SeqCst);
    FP_OFF.store(3 * TD_PAGE, Ordering::SeqCst);
    FP_LEN.store(1, Ordering::SeqCst);
    FP_BUF.store(buf_map(1, 0x6c)? as u64, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(fp_writer, 0)?;
    GRQ_STEP.store(5, Ordering::SeqCst);
    if !request_waiting(ch, 2000) {
        ensure!(
            false,
            "no request: done {} status {} count {}",
            FP_DONE.load(Ordering::SeqCst),
            FP_STATUS.load(Ordering::SeqCst) as i64,
            FP_COUNT.load(Ordering::SeqCst)
        );
    }
    let (off, len, kind, _) = grant_request_at(ch)?;
    ensure_eq!(
        (off, kind),
        (3 * TD_PAGE, rt::abi::pager::GRANT),
        "the write asks for its page"
    );
    sys::thread_interrupt(t);
    wait_signal(t, sig::TERMINATED, 2000, "the interrupt ends the wait")?;
    sys::handle_close(t);
    ensure_eq!(
        FP_STATUS.load(Ordering::SeqCst) as i64,
        S::Interrupted as i64,
        "INTERRUPTED"
    );
    ok(
        sys::pager_grant(pager, v, off, len.max(TD_PAGE)),
        "the late grant",
    )?;
    GRQ_STEP.store(6, Ordering::SeqCst);
    let (noff, _, nkind, nwho) = grant_request_at(ch)?;
    ensure_eq!(
        (noff, nkind, nwho),
        (off, rt::abi::pager::GRANT, rt::abi::pager::UNUSED),
        "an interrupted wait tells the pager too"
    );
    fp_no_request(ch, "after the interrupt's notice")?;
    // (5) a write that stores under its grant tells nothing, whatever it does after (the exact look at the first page, S7)
    FP_OFF.store(TD_PAGE, Ordering::SeqCst);
    FP_DONE.store(0, Ordering::SeqCst);
    let t = new_thread(fp_writer, 0)?;
    GRQ_STEP.store(7, Ordering::SeqCst);
    let (off, len, kind, _) = grant_request_at(ch)?;
    ensure_eq!(kind, rt::abi::pager::GRANT, "a request a fifth time");
    ok(
        sys::pager_grant(pager, v, off, len.max(TD_PAGE)),
        "grant for the store",
    )?;
    wait_signal(t, sig::TERMINATED, 2000, "the write ends")?;
    sys::handle_close(t);
    ensure_eq!(FP_STATUS.load(Ordering::SeqCst), 0, "stored");
    fp_no_request(ch, "after a store under the grant")?;
    for h in [s_keep, vw, v, pager, ch, mine] {
        sys::handle_close(h);
    }
    Ok(())
}

/// T394 (B1, orphan source a): **a mapped store whose thread is killed while its request waits leaves no grant for nobody**: the child's store faults and asks (the fifth word 1); the child is killed; the pager grants
/// (the answer was on its way) and then finds the notice (`UNUSED`, the page's range) on the channel, once: a held request for it would have been dropped by it.
pub fn a_mapped_store_killed_at_its_grant_tells_the_pager() -> Outcome {
    let (pager, ch, v) = trap_file()?;
    let vw = view(v)?;
    let (child, mine) = launch(90)?;
    child_ready(child, mine)?;
    ensure_eq!(
        st(sys::process_map(
            child,
            vw,
            TD_MAP,
            0,
            4 * TD_PAGE,
            PF_R | PF_W | MW
        )),
        Some(S::Ok),
        "map the file into the child"
    );
    ensure_eq!(
        st(sys::channel_write(
            mine,
            b"go".as_ptr(),
            2,
            core::ptr::null(),
            0
        )),
        Some(S::Ok),
        "tell the child to store"
    );
    GRQ_STEP.store(10, Ordering::SeqCst);
    let (off, len, kind, who) = grant_request_at(ch)?;
    ensure_eq!(
        (off, kind, who),
        (TD_PAGE, rt::abi::pager::GRANT, rt::abi::pager::BY_FAULT),
        "the store asks, as a fault"
    );
    ensure_eq!(
        st(sys::process_kill(child, -5)),
        Some(S::Ok),
        "kill the child"
    );
    ok(
        sys::pager_grant(pager, v, off, len.max(TD_PAGE)),
        "grant the page",
    )?;
    wait_ended(child, 2000)?;
    GRQ_STEP.store(11, Ordering::SeqCst);
    let (noff, _, nkind, nwho) = grant_request_at(ch)?;
    // (which notice depends on whether the child's thread left its wait before the grant came (the key's last waiter gone: `UNUSED_FAULT`) or the grant reached it first (the range's `UNUSED`): the kill and the grant race; either tells the pager, at the key)
    ensure_eq!(
        (noff, nkind),
        (TD_PAGE, rt::abi::pager::GRANT),
        "the notice"
    );
    ensure!(
        nwho == rt::abi::pager::UNUSED || nwho == rt::abi::pager::UNUSED_FAULT,
        "a killed store tells the pager its grant went unused or its wait is gone ({nwho})"
    );
    fp_no_request(ch, "after the one notice")?;
    for h in [vw, v, pager, ch, mine, child] {
        sys::handle_close(h);
    }
    Ok(())
}

/// T394 (round 4, B1): **a mapped store killed while its request waits, the pager not having answered, tells the pager its wait is gone**: the child's store asks (the fifth word 1); the child is killed; it was the last waiter
/// of its key, so the kernel posts `UNUSED_FAULT` with the key (the page), once, which drops the request a server holds for it; a server that granted after it would have granted a thread that is gone.
pub fn a_mapped_store_killed_while_it_waits_tells_the_pager_its_wait_is_gone() -> Outcome {
    let (pager, ch, v) = trap_file()?;
    let vw = view(v)?;
    let (child, mine) = launch(90)?;
    child_ready(child, mine)?;
    ensure_eq!(
        st(sys::process_map(
            child,
            vw,
            TD_MAP,
            0,
            4 * TD_PAGE,
            PF_R | PF_W | MW
        )),
        Some(S::Ok),
        "map the file into the child"
    );
    ensure_eq!(
        st(sys::channel_write(
            mine,
            b"go".as_ptr(),
            2,
            core::ptr::null(),
            0
        )),
        Some(S::Ok),
        "tell the child to store"
    );
    GRQ_STEP.store(10, Ordering::SeqCst);
    let (off, len, kind, who) = grant_request_at(ch)?;
    ensure_eq!(
        (off, kind, who),
        (TD_PAGE, rt::abi::pager::GRANT, rt::abi::pager::BY_FAULT),
        "the store asks, as a fault"
    );
    ensure_eq!(
        st(sys::process_kill(child, -5)),
        Some(S::Ok),
        "kill the child"
    );
    let _ = len;
    wait_ended(child, 2000)?;
    GRQ_STEP.store(11, Ordering::SeqCst);
    let (noff, _, nkind, nwho) = grant_request_at(ch)?;
    ensure_eq!(
        (noff, nkind, nwho),
        (TD_PAGE, rt::abi::pager::GRANT, rt::abi::pager::UNUSED_FAULT),
        "a killed store tells the pager its wait is gone"
    );
    fp_no_request(ch, "after the one notice")?;
    for h in [vw, v, pager, ch, mine, child] {
        sys::handle_close(h);
    }
    Ok(())
}

/// T394 (B1, orphan source c): **a call that copies into a page of a mapped trapped file and is interrupted while it waits for the grant tells the pager**: `channel_read` into a clean page asks (fifth word 1); the
/// thread is interrupted and the call ends INTERRUPTED with no effect; the pager is told once, with the page's range.
pub fn a_system_call_interrupted_in_a_copy_into_a_mapped_file_tells_the_pager() -> Outcome {
    let me = me()?;
    let (pager, ch, v) = trap_file()?;
    let vw = view(v)?;
    ensure_eq!(
        st(sys::process_map(
            me,
            vw,
            TD_MAP,
            0,
            4 * TD_PAGE,
            PF_R | PF_W | MW
        )),
        Some(S::Ok),
        "map the view"
    );
    let c = ok(sys::channel_create(), "channel_create")?;
    let (a, b) = (c.a1 as u64, c.a2 as u64);
    ok(
        sys::channel_write(a, b"hello".as_ptr(), 5, core::ptr::null(), 0),
        "channel_write",
    )?;
    TD_CH.store(b, Ordering::SeqCst);
    TD_ADDR.store(TD_MAP + 2 * TD_PAGE + 16, Ordering::SeqCst);
    TD_DONE.store(0, Ordering::SeqCst);
    TD_STATUS.store(0, Ordering::SeqCst);
    let t = new_thread(td_reader, 0)?;
    GRQ_STEP.store(12, Ordering::SeqCst);
    let (off, len, kind, who) = grant_request_at(ch)?;
    ensure_eq!(
        (off, kind, who),
        (2 * TD_PAGE, rt::abi::pager::GRANT, rt::abi::pager::BY_FAULT),
        "the call's copy asks for the page it writes"
    );
    sys::thread_interrupt(t);
    wait_signal(t, sig::TERMINATED, 2000, "the interrupt ends the call")?;
    sys::handle_close(t);
    ensure_eq!(
        TD_STATUS.load(Ordering::SeqCst) as i64,
        S::Interrupted as i64,
        "INTERRUPTED"
    );
    ok(
        sys::pager_grant(pager, v, off, len.max(TD_PAGE)),
        "the late grant",
    )?;
    GRQ_STEP.store(13, Ordering::SeqCst);
    let (noff, _, nkind, nwho) = grant_request_at(ch)?;
    ensure_eq!(
        (noff, nkind, nwho),
        (
            2 * TD_PAGE,
            rt::abi::pager::GRANT,
            rt::abi::pager::UNUSED_FAULT
        ),
        "an interrupted copy tells the pager its grant went unused"
    );
    fp_no_request(ch, "after the one notice")?;
    sys::process_unmap_range(me, TD_MAP, 4 * TD_PAGE);
    for h in [a, b, vw, v, pager, ch] {
        sys::handle_close(h);
    }
    Ok(())
}
