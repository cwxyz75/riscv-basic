//! AB9: the conformance program of the system library. It is built against `libsys` and `abi` only (no `rt`: its own `_start` and panic handler, about
//! a hundred lines), so it checks the contract as a stranger to this repository would meet it: find the library from the base the kernel passes in `a2`,
//! call its `sys_` functions, and see the statuses `SYSCALLS.md` documents. The boot-time suite starts it and reports its verdict (the exit code is the
//! number of checks that failed; each failure is one message on the bootstrap channel).
//!
//! What it checks: every call of the table has its function; each function (but the two that end the caller) answers a call made with nothing valid
//! with a status the ABI defines and not `BAD_SYSCALL`; a number nothing defines is `BAD_SYSCALL`; `sys_abi_version` agrees with the data page (its major in `a1` and minor in `a2`); the
//! clock does not go back; a VMO, a channel and an event do what the reference says, with the errors it lists for a bad handle, a closed peer and a short buffer.
#![no_std]
#![no_main]

use core::arch::{asm, global_asm};

use abi::status::Status;
use libsys::Image;

global_asm!(
    r#"
    .section .text._start
    .globl _start
_start:
    call conformance_start
1:
    j 1b
"#
);

/// The ABI note (AC1b): this program has no `rt`, so it emits the note itself, from the same constants (`abi::version`), for the loaders that read it
/// from the file (the build check of `kernel/build.rs` holds it to it too).
#[repr(C, align(4))]
struct AbiNote([u8; abi::version::NOTE_BYTES]);

#[used]
#[link_section = ".note.sysabi"]
static ABI_NOTE: AbiNote = AbiNote(abi::version::note(abi::version::MAJOR, abi::version::MINOR));

/// A word of writable data: the program's linker script starts the read-write segment on a page of its own only when there is something in it (a segment
/// that shared a page with the read-only one would overlap it, and the loader refuses that).
#[used]
static mut WRITABLE: [usize; 2] = [1, 2];

struct Lib<'a> {
    img: Image<'a>,
    base: usize,
}

#[derive(Clone, Copy)]
struct Ret {
    status: i32,
    a1: usize,
    a2: usize,
}

impl Lib<'_> {
    fn at(&self, symbol: &str) -> Option<usize> {
        self.img
            .lookup(symbol)
            .map(|s| self.base.wrapping_add(s.value as usize))
    }

    /// Call the function named `symbol` (the library has it: the table check above found every one).
    fn call(&self, symbol: &str, args: [usize; 6]) -> Ret {
        let f = self.at(symbol).unwrap_or(0);
        if f == 0 {
            return Ret {
                status: 1,
                a1: 0,
                a2: 0,
            };
        }
        self.jump(f, args, 0)
    }

    fn jump(&self, f: usize, args: [usize; 6], a6: usize) -> Ret {
        let (status, a1): (usize, usize);
        let a2: usize;
        // SAFETY: `f` is the address of a function in the library the kernel mapped (read-only, executable): it makes the call and returns, touching only
        // `a7` and the result registers (the ABI preserves the rest), which `clobber_abi` and the outputs declare, and a frame of its own below `sp` (given back before it returns;
        // the block does not say `nostack`).
        unsafe {
            asm!(
                "jalr {f}",
                f = in(reg) f,
                inlateout("a0") args[0] => status,
                inlateout("a1") args[1] => a1,
                inlateout("a2") args[2] => a2,
                in("a3") args[3],
                in("a4") args[4],
                in("a5") args[5],
                in("a6") a6,
                clobber_abi("C"),
                // (no `nostack`: a library function may use the stack, as `sys_port_wait` does, T313)
            );
        }
        Ret {
            status: status as i32,
            a1,
            a2,
        }
    }

    /// The call for a number the library has no function for (`sys_raw`: the number in `a6`).
    fn raw(&self, number: usize) -> Ret {
        match self.at("sys_raw") {
            Some(f) => self.jump(f, [0; 6], number),
            None => Ret {
                status: 1,
                a1: 0,
                a2: 0,
            },
        }
    }
}

struct Report {
    bootstrap: usize,
    failed: i32,
    /// How many checks have run, and the number of the first that failed (the exit code carries both: failed | first << 8).
    seen: i32,
    first: i32,
}

impl Report {
    fn expect(&mut self, lib: &Lib, ok: bool, what: &str) {
        self.seen += 1;
        if !ok {
            if self.failed == 0 {
                self.first = self.seen;
            }
            self.failed += 1;
            lib.call(
                "sys_channel_write",
                [
                    self.bootstrap,
                    what.as_ptr() as usize,
                    what.len().min(200),
                    0,
                    0,
                    0,
                ],
            );
        }
    }
}

fn defined(status: i32) -> bool {
    Status::from_code(status).is_some() || status > 0
}

#[no_mangle]
extern "C" fn conformance_start(_arg: usize, _a1: usize, base: usize) -> ! {
    // (the bootstrap channel is handle 1, `abi::BOOTSTRAP_HANDLE`: SYSCALLS.md "The bootstrap handle"; `a1` holds nothing at start)
    let bootstrap = abi::BOOTSTRAP_HANDLE.0 as usize;
    // SAFETY: the kernel mapped the library's first segment at `base` (read-only, at least a page), and nothing unmaps it.
    let head = unsafe { core::slice::from_raw_parts(base as *const u8, 4096) };
    let len = libsys::image::image_len(head).unwrap_or(0);
    // SAFETY: as above, for the segment's whole length.
    let bytes = unsafe { core::slice::from_raw_parts(base as *const u8, len) };
    let Ok(img) = Image::new(bytes) else {
        exit_raw(100);
    };
    let lib = Lib { img, base };
    let mut r = Report {
        bootstrap,
        failed: 0,
        seen: 0,
        first: 0,
    };
    run(&lib, &mut r);
    let code = (r.failed | r.first << 8) as usize;
    lib.call("sys_process_exit", [code, 0, 0, 0, 0, 0]);
    exit_raw(102) // (process_exit does not return)
}

/// The library could not be read: the only way left to say so is to stop with a code (an illegal instruction: the process ends with its own).
fn exit_raw(_code: i32) -> ! {
    // SAFETY: `unimp` is an illegal instruction; the process ends.
    unsafe { asm!("unimp", options(noreturn)) }
}

fn run(lib: &Lib, r: &mut Report) {
    // every call of the table has its function, and the two that end the caller are named
    for &(name, _) in abi::syscall::TABLE {
        let has = lib
            .img
            .symbols()
            .any(|s| libsys::is_wrapper_of(s.name, name));
        r.expect(lib, has, name);
    }
    // the library's own functions, which have no kernel number, are there too (AC1), and `port_wait` answers a call made with nothing valid as a call does
    for sym in ["sys_clock_get", "sys_port_wait", "sys_abi_version"] {
        r.expect(lib, lib.at(sym).is_some(), sym);
    }
    let w = lib.call("sys_port_wait", [0; 6]);
    r.expect(
        lib,
        defined(w.status) && w.status != Status::BadSyscall.code(),
        "sys_port_wait with nothing valid",
    );
    // authority is only ever a handle (AC1, P2): the library has no function that makes the root job, the root resource or a debug resource out of
    // nothing, and none for the two old DMA calls (their numbers are free)
    for sym in [
        "sys_job_root",
        "sys_resource_root",
        "sys_debug_root",
        "sys_vmo_create_dma",
        "sys_vmo_phys_addr",
        // the two limits that were calls of their own are fields of the limits record now (AC3)
        "sys_job_set_region_limit",
        "sys_job_set_io_limits",
        // the six introspection calls `object_get_info` replaced (AC5, P7)
        "sys_object_info",
        "sys_vmo_get_size",
        "sys_process_info",
        "sys_thread_info",
        "sys_job_info",
        "sys_thread_get_sched",
    ] {
        r.expect(lib, lib.at(sym).is_none(), sym);
    }
    // a call made with nothing valid (all arguments zero) answers with a status the ABI defines
    for &(name, _) in abi::syscall::TABLE {
        if name == "PROCESS_EXIT" || name == "THREAD_EXIT" {
            continue;
        }
        let sym = symbol(name);
        // (handle 0 names the caller to the thread calls, and by now it has a thread object, from `thread_self` earlier in this loop: `thread_suspend` of
        // zeros would stop this program for ever, so it is given no handle that resolves)
        let a0 = if name == "THREAD_SUSPEND" {
            usize::MAX
        } else {
            0
        };
        let st = lib.call(sym.as_str(), [a0, 0, 0, 0, 0, 0]).status;
        let ok = defined(st) && st != Status::BadSyscall.code();
        r.expect(lib, ok, name);
    }
    // numbers nothing defines
    r.expect(
        lib,
        lib.raw(999).status == Status::BadSyscall.code(),
        "number 999 is BAD_SYSCALL",
    );
    r.expect(
        lib,
        lib.raw(abi::syscall::number(129)).status == Status::BadSyscall.code(),
        "an unassigned number is BAD_SYSCALL",
    );
    // the version
    // (AC1b: `a1` the major and `a2` the minor, each the data page's word; and a program that runs at all fits the kernel it runs on)
    let v = lib.call("sys_abi_version", [0; 6]);
    let page = lib.at("libsys_data").unwrap_or(0);
    let words = if page == 0 {
        (u64::MAX, u64::MAX)
    } else {
        // SAFETY: `libsys_data` is the data page the kernel mapped read-only after the library's text (a page, at least `WORDS * 8` bytes of it are the words).
        unsafe {
            (
                core::ptr::read_volatile((page as *const u64).add(libsys::page::ABI_VERSION)),
                core::ptr::read_volatile((page as *const u64).add(libsys::page::ABI_MINOR_WORD)),
            )
        }
    };
    r.expect(
        lib,
        v.status == 0 && v.a1 as u64 == words.0 && v.a2 as u64 == words.1,
        "sys_abi_version is the data page's major and minor",
    );
    r.expect(
        lib,
        abi::version::compatible(
            (abi::version::MAJOR, abi::version::MINOR),
            (v.a1 as u32, v.a2 as u32),
        ),
        "the version this program was built for fits the kernel's",
    );
    // the clock does not go back
    let (t1, t2) = (
        lib.call("sys_clock_get", [0; 6]),
        lib.call("sys_clock_get", [0; 6]),
    );
    r.expect(
        lib,
        t1.status == 0 && t2.status == 0 && t2.a1 >= t1.a1,
        "the clock is monotonic",
    );
    memory(lib, r);
    channels(lib, r);
    ports(lib, r);
    edge_bindings(lib, r);
    port_limits(lib, r);
    futexes(lib, r);
    events(lib, r);
    timers(lib, r);
    rights(lib, r);
    records(lib, r);
    topics(lib, r);
    names(lib, r);
    mappings(lib, r);
}

/// `"sys_"` and the constant's name in lower case, in a buffer (no allocation here).
struct Sym {
    buf: [u8; 48],
    len: usize,
}

impl Sym {
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

fn symbol(constant: &str) -> Sym {
    let mut s = Sym {
        buf: [0; 48],
        len: 0,
    };
    for b in b"sys_"
        .iter()
        .copied()
        .chain(constant.bytes().map(|c| c.to_ascii_lowercase()))
    {
        if s.len < 48 {
            s.buf[s.len] = b;
            s.len += 1;
        }
    }
    s
}

fn memory(lib: &Lib, r: &mut Report) {
    let c = lib.call("sys_vmo_create", [4096, 0, 0, 0, 0, 0]);
    r.expect(lib, c.status == 0, "vmo_create");
    let vmo = c.a1;
    let mut rec = [0u8; abi::info::MAX_BYTES];
    let size = info(lib, vmo, abi::info::VMO, &mut rec);
    r.expect(
        lib,
        size.status == 0 && abi::info::VmoInfo::from_bytes(&rec).size == 4096,
        "the VMO topic's size",
    );
    let src = *b"conformance";
    let w = lib.call(
        "sys_vmo_write",
        [vmo, 8, src.as_ptr() as usize, src.len(), 0, 0],
    );
    r.expect(lib, w.status == 0, "vmo_write");
    let mut back = [0u8; 11];
    let rd = lib.call(
        "sys_vmo_read",
        [vmo, 8, back.as_mut_ptr() as usize, back.len(), 0, 0],
    );
    r.expect(
        lib,
        rd.status == 0 && back == src,
        "vmo_read returns what was written",
    );
    let past = lib.call(
        "sys_vmo_read",
        [vmo, 4090, back.as_mut_ptr() as usize, 11, 0, 0],
    );
    r.expect(
        lib,
        past.status == Status::InvalidArgs.code(),
        "vmo_read past the end is INVALID_ARGS",
    );
    // (AVR2: a read request through the library's symbols: made, complete at once for an anonymous VMO, its bytes read, its handle closed)
    let req = lib.call("sys_vmo_read_async", [vmo, 8, 11, 0, 0, 0]);
    r.expect(lib, req.status == 0, "vmo_read_async");
    let mut got = [0u8; 11];
    let res = lib.call(
        "sys_vmo_read_result",
        [req.a1, got.as_mut_ptr() as usize, got.len(), 0, 0, 0],
    );
    r.expect(
        lib,
        res.status == 0 && res.a1 == 0 && res.a2 == 11 && got == src,
        "vmo_read_result returns what was written",
    );
    // (STR1: a file VMO and a stream through the library's symbols: the content size, a write through the stream, a read of it back, the end by `stream_seek`)
    let fv = lib.call("sys_vmo_create", [4096, 0, 0, 0, 0, 0]);
    r.expect(lib, fv.status == 0, "vmo_create for a file");
    r.expect(
        lib,
        lib.call("sys_vmo_set_content_size", [fv.a1, 0, 0, 0, 0, 0])
            .status
            == 0,
        "vmo_set_content_size",
    );
    let fs = lib.call("sys_stream_create", [fv.a1, 3, 0, 0, 0, 0]);
    r.expect(lib, fs.status == 0, "stream_create");
    let text = *b"stream";
    let wiov = [text.as_ptr() as usize, text.len()];
    let wargs = [
        abi::stream::ARGS_V1 as usize,
        wiov.as_ptr() as usize,
        1,
        abi::stream::AT_SEEK as usize,
    ];
    let wr = lib.call(
        "sys_stream_writev",
        [fs.a1, wargs.as_ptr() as usize, 32, 0, 0, 0],
    );
    r.expect(
        lib,
        wr.status == 0 && wr.a1 == 6,
        "stream_writev writes the bytes",
    );
    r.expect(
        lib,
        lib.call("sys_stream_seek", [fs.a1, 0, 0, 0, 0, 0]).a1 == 0,
        "stream_seek to the start",
    );
    let mut back6 = [0u8; 6];
    let riov = [back6.as_mut_ptr() as usize, 6];
    let rargs = [
        abi::stream::ARGS_V1 as usize,
        riov.as_ptr() as usize,
        1,
        abi::stream::AT_SEEK as usize,
    ];
    let rd = lib.call(
        "sys_stream_readv",
        [fs.a1, rargs.as_ptr() as usize, 32, 0, 0, 0],
    );
    r.expect(
        lib,
        rd.status == 0 && rd.a1 == 6 && back6 == text,
        "stream_readv returns what was written",
    );
    r.expect(
        lib,
        lib.call("sys_stream_seek", [fs.a1, 2, 0, 0, 0, 0]).a1 == 6,
        "the end of the file is the content size",
    );
    r.expect(
        lib,
        lib.call(
            "sys_stream_set_flags",
            [fs.a1, abi::stream::APPEND as usize, 0, 0, 0, 0],
        )
        .status
            == 0,
        "stream_set_flags",
    );
    // (the object's rights are WAIT and READ: no DUPLICATE, no TRANSFER; a short buffer is BUFFER_TOO_SMALL and the request's own handle is the only name for it)
    let dup = lib.call("sys_handle_duplicate", [req.a1, 1, 0, 0, 0, 0]);
    r.expect(
        lib,
        dup.status == Status::AccessDenied.code(),
        "a read request's handle cannot be duplicated",
    );
    let small = lib.call(
        "sys_vmo_read_result",
        [req.a1, got.as_mut_ptr() as usize, 3, 0, 0, 0],
    );
    r.expect(
        lib,
        small.status == Status::BufferTooSmall.code(),
        "vmo_read_result with a short buffer is BUFFER_TOO_SMALL",
    );
    r.expect(
        lib,
        lib.call("sys_vmo_read_result", [vmo, 0, 0, 0, 0, 0]).status == Status::WrongType.code(),
        "vmo_read_result of a VMO handle is WRONG_TYPE",
    );
    r.expect(
        lib,
        lib.call("sys_handle_close", [req.a1, 0, 0, 0, 0, 0]).status == 0,
        "the request's handle closes",
    );
    r.expect(
        lib,
        lib.call("sys_handle_close", [vmo, 0, 0, 0, 0, 0]).status == 0,
        "handle_close",
    );
    r.expect(
        lib,
        info(lib, vmo, abi::info::VMO, &mut rec).status == Status::BadHandle.code(),
        "a closed handle is BAD_HANDLE",
    );
}

fn channels(lib: &Lib, r: &mut Report) {
    let c = lib.call("sys_channel_create", [0; 6]);
    r.expect(lib, c.status == 0, "channel_create");
    let (a, b) = (c.a1, c.a2);
    // a creating call names the job it charges, as its argument (AC4): a stale handle there is BAD_HANDLE, and the caller's own job is 0
    let named = lib.call("sys_channel_create", [usize::MAX - 7, 0, 0, 0, 0, 0]);
    r.expect(
        lib,
        named.status == Status::BadHandle.code(),
        "channel_create naming a stale job is BAD_HANDLE",
    );
    let msg = *b"ping";
    let w = lib.call(
        "sys_channel_write",
        [a, msg.as_ptr() as usize, msg.len(), 0, 0, 0],
    );
    r.expect(lib, w.status == 0, "channel_write");
    let mut got = [0u8; 4];
    // a buffer that is too small leaves the message queued
    let short = lib.call(
        "sys_channel_read",
        [b, got.as_mut_ptr() as usize, 1, 0, 0, 0],
    );
    r.expect(
        lib,
        short.status == Status::BufferTooSmall.code(),
        "a short buffer is BUFFER_TOO_SMALL",
    );
    let rd = lib.call(
        "sys_channel_read",
        [b, got.as_mut_ptr() as usize, 4, 0, 0, 0],
    );
    r.expect(
        lib,
        rd.status == 0 && got == msg,
        "channel_read returns what was written",
    );
    let empty = lib.call(
        "sys_channel_read",
        [b, got.as_mut_ptr() as usize, 4, 0, 0, 0],
    );
    r.expect(
        lib,
        empty.status == Status::ShouldWait.code(),
        "an empty channel is SHOULD_WAIT",
    );
    // (OD419, NR9: -16 was "call again now" and is retired: no status is named by it, and `defined` (every call of this sweep) refuses it; SHOULD_WAIT is only "would block")
    r.expect(
        lib,
        Status::from_code(-16).is_none() && !defined(-16) && empty.status != -16,
        "-16 is no status and the read above did not answer it",
    );
    lib.call("sys_handle_close", [a, 0, 0, 0, 0, 0]);
    let gone = lib.call(
        "sys_channel_read",
        [b, got.as_mut_ptr() as usize, 4, 0, 0, 0],
    );
    r.expect(
        lib,
        gone.status == Status::PeerClosed.code(),
        "a read from a channel whose peer closed is PEER_CLOSED",
    );
    let wg = lib.call(
        "sys_channel_write",
        [b, msg.as_ptr() as usize, msg.len(), 0, 0, 0],
    );
    r.expect(
        lib,
        wg.status == Status::PeerClosed.code(),
        "a write to a channel whose peer closed is PEER_CLOSED",
    );
    lib.call("sys_handle_close", [b, 0, 0, 0, 0, 0]);
    // KLIM6 (ABI 1.2): the capacity of a channel end's inbound queue, and the CHANNEL topic that reads it
    let pair = lib.call("sys_channel_create", [0; 6]);
    let (x, y) = (pair.a1, pair.a2);
    let mut rec = [0u8; abi::info::MAX_BYTES];
    let whole = info(lib, y, abi::info::CHANNEL, &mut rec);
    r.expect(
        lib,
        whole.status == 0
            && whole.a1 == abi::info::ChannelInfo::BYTES
            && abi::info::ChannelInfo::from_bytes(&rec).capacity
                == abi::limits::CHANNEL_CAPACITY_DEFAULT as u64,
        "the CHANNEL topic reads the default capacity",
    );
    let set = lib.call("sys_channel_set_capacity", [y, 1 << 20, 0, 0, 0, 0]);
    r.expect(lib, set.status == 0, "channel_set_capacity");
    let again = info(lib, y, abi::info::CHANNEL, &mut rec);
    r.expect(
        lib,
        again.status == 0 && abi::info::ChannelInfo::from_bytes(&rec).capacity == 1 << 20,
        "the capacity is what was set",
    );
    let low = lib.call("sys_channel_set_capacity", [y, 1, 0, 0, 0, 0]);
    r.expect(
        lib,
        low.status == Status::InvalidArgs.code(),
        "a capacity below one maximum message is INVALID_ARGS",
    );
    let bad = lib.call(
        "sys_channel_set_capacity",
        [0x7777_0001, 1 << 20, 0, 0, 0, 0],
    );
    r.expect(
        lib,
        bad.status == Status::BadHandle.code(),
        "channel_set_capacity on no handle is BAD_HANDLE",
    );
    lib.call("sys_handle_close", [x, 0, 0, 0, 0, 0]);
    lib.call("sys_handle_close", [y, 0, 0, 0, 0, 0]);
}

/// IPF1 (ABI 23.1): `channel_reply_wait` through the library: the message is written and the packets that are ready are taken, `a2` saying the message was
/// sent; a record shorter than its first version is INVALID_ARGS with nothing sent.
fn reply_wait(lib: &Lib, r: &mut Report, port: usize) {
    let ch = lib.call("sys_channel_create", [0; 6]);
    r.expect(lib, ch.status == 0, "channel_create");
    let (a, b) = (ch.a1, ch.a2);
    let queued = lib.call("sys_port_queue", [port, 9, 0, 0, 0, 0]);
    r.expect(lib, queued.status == 0, "port_queue");
    let msg = *b"hi";
    let mut packet = [0u64; abi::limits::PORT_PACKET_BYTES / 8];
    let mut record = [0u64; abi::reply_wait::WORDS];
    record[abi::reply_wait::CHANNEL] = a as u64;
    record[abi::reply_wait::BYTES] = msg.as_ptr() as u64;
    record[abi::reply_wait::NBYTES] = msg.len() as u64;
    record[abi::reply_wait::PORT] = port as u64;
    record[abi::reply_wait::BUFFER] = packet.as_mut_ptr() as u64;
    record[abi::reply_wait::CAPACITY] = 1;
    record[abi::reply_wait::RECORD_SIZE] = abi::limits::PORT_PACKET_BYTES as u64;
    let at = record.as_ptr() as usize;
    let short = lib.call(
        "sys_channel_reply_wait",
        [at, abi::reply_wait::BYTES_V1 - 8, 0, 0, 0, 0],
    );
    r.expect(
        lib,
        short.status == Status::InvalidArgs.code() && short.a2 == 0,
        "channel_reply_wait: a short record is INVALID_ARGS, nothing sent",
    );
    let both = lib.call(
        "sys_channel_reply_wait",
        [at, abi::reply_wait::BYTES_V1, 0, 0, 0, 0],
    );
    r.expect(
        lib,
        both.status == 0 && both.a1 == 1 && both.a2 == 1 && packet[0] == 9,
        "channel_reply_wait writes the message and takes the packet",
    );
    let mut got = [0u8; 8];
    let rd = lib.call(
        "sys_channel_read",
        [b, got.as_mut_ptr() as usize, got.len(), 0, 0, 0],
    );
    r.expect(
        lib,
        rd.status == 0 && rd.a1 == 2 && got.starts_with(b"hi"),
        "the message of channel_reply_wait arrives",
    );
    lib.call("sys_handle_close", [a, 0, 0, 0, 0, 0]);
    lib.call("sys_handle_close", [b, 0, 0, 0, 0, 0]);
}

/// OF3: user packets and the versioned wait record through the library (ABI 19): `port_queue` posts a key and four words, `port_wait_many` takes 48-byte records
/// (`abi::port_packet`: key, observed, kind, payload), a record shorter than that leaves the packet queued (the library's 16-byte `sys_port_wait` among them),
/// the record size is checked, and the right to queue is WRITE. A channel end is WRITABLE while its peer's queue has room for a maximum-size message.
fn ports(lib: &Lib, r: &mut Report) {
    let p = lib.call("sys_port_create", [0; 6]);
    r.expect(lib, p.status == 0, "port_create");
    let port = p.a1;
    let q = lib.call("sys_port_queue", [port, 0x1234, 1, 2, 3, 4]);
    r.expect(lib, q.status == 0, "port_queue");
    let sig = lib.call("sys_object_signals", [port, 0, 0, 0, 0, 0]);
    r.expect(
        lib,
        sig.status == 0 && sig.a1 & (1 << 0) != 0,
        "a port with a packet is READABLE",
    );
    // the 16-byte wrapper cannot take the payload: the packet stays queued
    let w = lib.call("sys_port_wait", [port, 0, 0, 0, 0, 0]);
    r.expect(
        lib,
        w.status == Status::BufferTooSmall.code(),
        "sys_port_wait leaves a user packet queued (BUFFER_TOO_SMALL)",
    );
    let mut rec = [0u64; 12];
    let at = rec.as_mut_ptr() as usize;
    for (size, what) in [
        (0usize, "port_wait_many: record size 0 is INVALID_ARGS"),
        (15, "port_wait_many: record size 15 is INVALID_ARGS"),
        (4097, "port_wait_many: record size 4097 is INVALID_ARGS"),
    ] {
        let e = lib.call("sys_port_wait_many", [port, at, 1, 0, size, 0]);
        r.expect(lib, e.status == Status::InvalidArgs.code(), what);
    }
    let t = lib.call(
        "sys_port_wait_many",
        [port, at, 1, 0, abi::limits::PORT_PACKET_BYTES, 0],
    );
    let key = rec[0];
    let kind = rec[1] >> 32;
    r.expect(
        lib,
        t.status == 0 && t.a1 == 1 && key == 0x1234 && kind == u64::from(abi::port_packet::USER),
        "port_wait_many takes the packet with its key and kind",
    );
    r.expect(
        lib,
        rec[2..6] == [1, 2, 3, 4],
        "the payload is the four words, in order",
    );
    let again = lib.call(
        "sys_port_wait_many",
        [port, at, 1, 0, abi::limits::PORT_PACKET_BYTES, 0],
    );
    r.expect(
        lib,
        again.status == Status::TimedOut.code(),
        "a packet is delivered once",
    );
    reply_wait(lib, r, port);
    // WRITE is the right to queue
    let ro = lib.call(
        "sys_handle_duplicate",
        [
            port,
            (abi::rights::Rights::WAIT.0 | abi::rights::Rights::MANAGE.0) as usize,
            0,
            0,
            0,
            0,
        ],
    );
    if ro.status == 0 {
        let d = lib.call("sys_port_queue", [ro.a1, 1, 0, 0, 0, 0]);
        r.expect(
            lib,
            d.status == Status::AccessDenied.code(),
            "port_queue needs WRITE",
        );
        lib.call("sys_handle_close", [ro.a1, 0, 0, 0, 0, 0]);
    }
    lib.call("sys_handle_close", [port, 0, 0, 0, 0, 0]);
    // WRITABLE is room for a maximum-size message
    static mut BIG: [u8; 65536] = [0; 65536];
    let c = lib.call("sys_channel_create", [0; 6]);
    if c.status == 0 {
        // (the conformance program is single-threaded, and `BIG` is used only here)
        let big = core::ptr::addr_of_mut!(BIG) as usize;
        let writable = |h: usize| {
            let s = lib.call("sys_object_signals", [h, 0, 0, 0, 0, 0]);
            s.a1 & (1 << 1) != 0
        };
        let mut ok = writable(c.a1);
        for _ in 0..2 {
            ok &= lib
                .call("sys_channel_write", [c.a1, big, 65536, 0, 0, 0])
                .status
                == 0;
        }
        ok &= writable(c.a1); // room for one more maximum message (the default capacity holds three and a bit)
        ok &= lib
            .call("sys_channel_write", [c.a1, big, 65536, 0, 0, 0])
            .status
            == 0;
        r.expect(
            lib,
            ok && !writable(c.a1),
            "a channel end is not WRITABLE with less than a maximum message of room",
        );
        r.expect(
            lib,
            lib.call("sys_channel_write", [c.a1, big, 65536, 0, 0, 0])
                .status
                == Status::ShouldWait.code(),
            "and a maximum message does not fit",
        );
        lib.call("sys_handle_close", [c.a1, 0, 0, 0, 0, 0]);
        lib.call("sys_handle_close", [c.a2, 0, 0, 0, 0, 0]);
    }
}

/// IPF2 (ABI 24.0): `port_create` takes flags and a concurrency limit. The limit is read only with `abi::port_create_flags::LIMIT`, is 1 to
/// `abi::limits::PORT_LIMIT_MAX`, and a flag bit not defined, or a limit without the flag, is INVALID_ARGS.
fn port_limits(lib: &Lib, r: &mut Report) {
    const LIMIT: usize = abi::port_create_flags::LIMIT as usize;
    let max = abi::limits::PORT_LIMIT_MAX as usize;
    for (flags, limit, good) in [
        (LIMIT, 1, true),
        (LIMIT, max, true),
        (LIMIT, 0, false),
        (LIMIT, max + 1, false),
        (0, 1, false),
        (2, 0, false),
    ] {
        let p = lib.call("sys_port_create", [0, flags, limit, 0, 0, 0]);
        let want = if good { 0 } else { Status::InvalidArgs.code() };
        r.expect(lib, p.status == want, "port_create's flags and limit");
        if p.status == 0 {
            lib.call("sys_handle_close", [p.a1, 0, 0, 0, 0, 0]);
        }
    }
}

/// WOB3 (ABI 22.1): `port_bind` takes `abi::port_flags::EDGE`. An EDGE binding reports the bits asserted since its last report, once for any number of
/// arrivals, and is quiet until the next arrival whatever the level; `EDGE | ONESHOT` reports once and is disarmed until `port_rearm`, which does not
/// report the level; a flag bit not defined is INVALID_ARGS.
fn edge_bindings(lib: &Lib, r: &mut Report) {
    use abi::port_flags::{EDGE, ONESHOT};
    const READABLE: usize = 1;
    let p = lib.call("sys_port_create", [0; 6]);
    let c = lib.call("sys_channel_create", [0; 6]);
    if p.status != 0 || c.status != 0 {
        r.expect(lib, false, "edge: a port and a channel");
        return;
    }
    let (port, a, b) = (p.a1, c.a1, c.a2);
    let bind = |key: usize, flags: u64| {
        lib.call("sys_port_bind", [port, b, READABLE, key, flags as usize, 0])
            .status
    };
    r.expect(
        lib,
        bind(9, 4) == Status::InvalidArgs.code(),
        "port_bind: a flag bit not defined is INVALID_ARGS",
    );
    r.expect(lib, bind(1, EDGE) == 0, "port_bind accepts EDGE");
    let write = || lib.call("sys_channel_write", [a, b"m".as_ptr() as usize, 1, 0, 0, 0]);
    let wait = || lib.call("sys_port_wait", [port, 0, 0, 0, 0, 0]);
    r.expect(
        lib,
        wait().status == Status::TimedOut.code(),
        "an EDGE binding of a quiet end reports nothing",
    );
    write();
    write();
    let w = wait();
    r.expect(
        lib,
        w.status == 0 && w.a1 == 1 && w.a2 == READABLE,
        "two arrivals are one EDGE report of the bits asserted",
    );
    r.expect(
        lib,
        wait().status == Status::TimedOut.code(),
        "the EDGE binding is quiet while the end stays readable",
    );
    write();
    let w = wait();
    r.expect(
        lib,
        w.status == 0 && w.a1 == 1,
        "a third arrival is reported, though READABLE never fell",
    );
    lib.call("sys_port_unbind", [port, 1, 0, 0, 0, 0]);
    r.expect(
        lib,
        bind(2, EDGE | ONESHOT) == 0,
        "port_bind accepts EDGE | ONESHOT",
    );
    r.expect(
        lib,
        wait().a1 == 2,
        "EDGE | ONESHOT reports the bits set when it is made, once",
    );
    write();
    r.expect(
        lib,
        wait().status == Status::TimedOut.code(),
        "EDGE | ONESHOT is quiet until port_rearm",
    );
    r.expect(
        lib,
        lib.call("sys_port_rearm", [port, 2, 0, 0, 0, 0]).status == 0
            && wait().status == Status::TimedOut.code(),
        "port_rearm of an EDGE binding does not report the level",
    );
    write();
    r.expect(
        lib,
        wait().a1 == 2,
        "an arrival after the rearm is reported",
    );
    for h in [port, a, b] {
        lib.call("sys_handle_close", [h, 0, 0, 0, 0, 0]);
    }
}

/// OF4: the futex calls take a flags word through the library (ABI 20): a bit not defined is INVALID_ARGS (it was ignored before), `futex_requeue` is a call
/// of the library, and a shared futex is a place in a VMO: a plain VMO takes the flag.
fn futexes(lib: &Lib, r: &mut Report) {
    static WORDS: [core::sync::atomic::AtomicU32; 2] = [
        core::sync::atomic::AtomicU32::new(0),
        core::sync::atomic::AtomicU32::new(0),
    ];
    let a = WORDS[0].as_ptr() as usize;
    let b = WORDS[1].as_ptr() as usize;
    let invalid = Status::InvalidArgs.code();
    r.expect(
        lib,
        lib.call("sys_futex_wait", [a, 0, 0, 4, 0, 0]).status == invalid,
        "futex_wait: a flag bit not defined is INVALID_ARGS",
    );
    r.expect(
        lib,
        lib.call("sys_futex_wake", [a, 1, 4, 0, 0, 0]).status == invalid,
        "futex_wake: a flag bit not defined is INVALID_ARGS",
    );
    r.expect(
        lib,
        lib.call("sys_futex_wait", [a, 0, 0, 2, 0, 0]).status == invalid,
        "futex_wait: BITSET with a bitset of 0 is INVALID_ARGS",
    );
    r.expect(
        lib,
        lib.call("sys_futex_requeue", [a, a, 1, 1, 0, 0]).status == invalid,
        "futex_requeue: one futex twice is INVALID_ARGS",
    );
    r.expect(
        lib,
        lib.call("sys_futex_requeue", [a, b, 1, 1, 1, 0]).status == Status::ShouldWait.code(),
        "futex_requeue: a word that differs is SHOULD_WAIT",
    );
    let q = lib.call("sys_futex_requeue", [a, b, 1, 1, 0, 0]);
    r.expect(
        lib,
        q.status == 0 && q.a1 == 0 && q.a2 == 0,
        "futex_requeue with nobody asleep is (0, 0)",
    );
    r.expect(
        lib,
        lib.call("sys_futex_requeue", [a, b, 1, 1, 0, 2]).status == invalid,
        "futex_requeue: a requeue has no bitset",
    );
    // a plain VMO takes the SHARED flag, and a poll of an equal word is TIMED_OUT as the private one
    let v = lib.call("sys_vmo_create", [4096, 0, 0, 0, 0, 0]);
    let me = lib.call("sys_process_self", [0; 6]);
    if v.status == 0 && me.status == 0 {
        let m = lib.call(
            "sys_process_map",
            [
                me.a1,
                v.a1,
                0,
                0,
                4096,
                3 | abi::map_flags::ANYWHERE as usize,
            ],
        );
        if m.status == 0 {
            r.expect(
                lib,
                lib.call("sys_futex_wait", [m.a1, 0, 0, 1, 0, 0]).status == Status::TimedOut.code(),
                "futex_wait with SHARED on a plain VMO",
            );
            r.expect(
                lib,
                lib.call("sys_futex_wake", [m.a1, 1, 1, 0, 0, 0]).status == 0,
                "futex_wake with SHARED on a writable mapping",
            );
            lib.call("sys_process_unmap", [me.a1, m.a1, 0, 0, 0, 0]);
        }
        lib.call("sys_handle_close", [v.a1, 0, 0, 0, 0, 0]);
    }
}

fn events(lib: &Lib, r: &mut Report) {
    let e = lib.call("sys_event_create", [0; 6]);
    r.expect(lib, e.status == 0, "event_create");
    let ev = e.a1;
    let set = lib.call("sys_object_signal", [ev, 0, 1 << 24, 0, 0, 0]);
    r.expect(lib, set.status == 0, "object_signal");
    let sig = lib.call("sys_object_signals", [ev, 0, 0, 0, 0, 0]);
    r.expect(
        lib,
        sig.status == 0 && sig.a1 & (1 << 24) != 0,
        "the signal that was set is seen",
    );
    let w = lib.call("sys_object_wait", [ev, 1 << 24, 0, 0, 0, 0]);
    r.expect(
        lib,
        w.status == 0,
        "object_wait on a signalled object returns",
    );
    let none = lib.call("sys_object_wait", [ev, 1 << 25, 0, 0, 0, 0]);
    r.expect(
        lib,
        none.status == Status::TimedOut.code(),
        "object_wait on a signal that is not set times out",
    );
}

/// OF1: the timer object through the library: a deadline in the past fires in `timer_set` (the level `SIGNALED` is up), `timer_take` returns the expiry once and
/// puts the level down, `timer_cancel` clears, the record is a versioned `(ptr, size)` one (the size, a pointer, a byte past the known words, a flag, a clock),
/// and a handle without SET can wait and inspect and nothing more.
fn timers(lib: &Lib, r: &mut Report) {
    use abi::rights::{Rights, TimerRights};
    let t = lib.call("sys_timer_create", [0; 6]);
    r.expect(lib, t.status == 0, "timer_create");
    let tm = t.a1;
    let rec = [abi::timer::CLOCK_MONOTONIC, 1, 0, 0, 0, 0u64];
    let set = |rec: &[u64], bytes: usize| {
        lib.call("sys_timer_set", [tm, rec.as_ptr() as usize, bytes, 0, 0, 0])
    };
    let quiet = lib.call("sys_object_signals", [tm, 0, 0, 0, 0, 0]);
    r.expect(
        lib,
        quiet.status == 0 && quiet.a1 & abi::signals::SIGNALED as usize == 0,
        "a new timer is not signalled",
    );
    r.expect(
        lib,
        set(&rec, abi::timer::BYTES).status == 0,
        "timer_set with a deadline in the past",
    );
    let up = lib.call("sys_object_signals", [tm, 0, 0, 0, 0, 0]);
    r.expect(
        lib,
        up.status == 0 && up.a1 & abi::signals::SIGNALED as usize != 0,
        "a deadline in the past fired in the call",
    );
    let take = lib.call("sys_timer_take", [tm, 0, 0, 0, 0, 0]);
    r.expect(
        lib,
        take.status == 0 && take.a1 == 1,
        "timer_take returns the expiry",
    );
    let down = lib.call("sys_object_signals", [tm, 0, 0, 0, 0, 0]);
    r.expect(
        lib,
        down.a1 & abi::signals::SIGNALED as usize == 0
            && lib.call("sys_timer_take", [tm, 0, 0, 0, 0, 0]).a1 == 0,
        "and puts the level down",
    );
    r.expect(
        lib,
        set(&rec, 39).status == Status::InvalidArgs.code(),
        "a record of 39 bytes",
    );
    r.expect(
        lib,
        set(&rec, 4097).status == Status::InvalidArgs.code(),
        "a record over 4096 bytes",
    );
    r.expect(
        lib,
        lib.call("sys_timer_set", [tm, 8, 40, 0, 0, 0]).status == Status::InvalidArgs.code(),
        "a bad record pointer",
    );
    let mut long = [0u64; 8];
    long[1] = 1;
    r.expect(
        lib,
        set(&long, 64).status == 0,
        "a longer record with a zero tail",
    );
    long[7] = 1;
    r.expect(
        lib,
        set(&long, 64).status == Status::NotSupported.code(),
        "a byte past the known words",
    );
    let (flag, clock) = ([0, 1, 0, 0, 1, 0u64], [4, 1, 0, 0, 0, 0u64]);
    r.expect(
        lib,
        set(&flag, 40).status == Status::InvalidArgs.code(),
        "an unknown flag",
    );
    r.expect(
        lib,
        set(&clock, 40).status == Status::InvalidArgs.code(),
        "an unknown clock",
    );
    // OF2: the CPU clocks take a subject handle (word 5); the monotonic clock takes none
    let (mono_subject, cpu_none) = (
        [abi::timer::CLOCK_MONOTONIC, 1, 0, 0, 0, 7u64],
        [abi::timer::CLOCK_THREAD_CPU, 1 << 62, 0, 0, 0, 0u64],
    );
    r.expect(
        lib,
        set(&mono_subject, 48).status == Status::InvalidArgs.code(),
        "a subject on the monotonic clock",
    );
    r.expect(
        lib,
        set(&cpu_none, 48).status == Status::BadHandle.code(),
        "a CPU clock with no subject",
    );
    let sub_ev = lib.call("sys_event_create", [0; 6]);
    let cpu_ev = [
        abi::timer::CLOCK_PROCESS_CPU,
        1 << 62,
        0,
        0,
        0,
        sub_ev.a1 as u64,
    ];
    r.expect(
        lib,
        set(&cpu_ev, 48).status == Status::WrongType.code(),
        "an event is no CPU clock's subject",
    );
    let me_p = lib.call("sys_process_self", [0; 6]).a1 as u64;
    let cpu_me = [abi::timer::CLOCK_PROCESS_CPU, 1 << 62, 0, 0, 0, me_p];
    r.expect(
        lib,
        set(&cpu_me, 48).status == 0,
        "a timer on the process's own CPU clock",
    );
    let wrong = [abi::timer::CLOCK_THREAD_CPU, 1 << 62, 0, 0, 0, me_p];
    r.expect(
        lib,
        set(&wrong, 48).status == Status::WrongType.code(),
        "a process handle is no thread CPU clock's subject",
    );
    lib.call("sys_handle_close", [sub_ev.a1, 0, 0, 0, 0, 0]);
    r.expect(
        lib,
        lib.call("sys_timer_cancel", [tm, 0, 0, 0, 0, 0]).status == 0,
        "timer_cancel",
    );
    let mut buf = [0u8; abi::info::TimerInfo::BYTES];
    let rd = info(lib, tm, abi::info::TIMER, &mut buf);
    r.expect(
        lib,
        rd.status == 0 && rd.a1 == buf.len() && abi::info::TimerInfo::from_bytes(&buf).armed == 0,
        "the TIMER topic reads a cancelled timer",
    );
    let no_set = lib.call(
        "sys_handle_duplicate",
        [
            tm,
            (Rights::TIMER.0 & !TimerRights::SET.bits()) as usize,
            0,
            0,
            0,
            0,
        ],
    );
    r.expect(lib, no_set.status == 0, "a timer handle without SET");
    r.expect(
        lib,
        lib.call("sys_timer_take", [no_set.a1, 0, 0, 0, 0, 0])
            .status
            == Status::AccessDenied.code()
            && lib
                .call("sys_timer_cancel", [no_set.a1, 0, 0, 0, 0, 0])
                .status
                == Status::AccessDenied.code()
            && set_on(lib, no_set.a1, &rec).status == Status::AccessDenied.code(),
        "SET is the right of take, cancel and set",
    );
    let ev = lib.call("sys_event_create", [0; 6]);
    r.expect(
        lib,
        lib.call("sys_timer_take", [ev.a1, 0, 0, 0, 0, 0]).status == Status::WrongType.code(),
        "an event is no timer",
    );
    for h in [no_set.a1, ev.a1, tm] {
        lib.call("sys_handle_close", [h, 0, 0, 0, 0, 0]);
    }
}

/// `sys_timer_set(h, rec, 48)`.
fn set_on(lib: &Lib, h: usize, rec: &[u64; 6]) -> Ret {
    lib.call(
        "sys_timer_set",
        [h, rec.as_ptr() as usize, abi::timer::BYTES, 0, 0, 0],
    )
}

/// AC2, P3: the rights are generic (bits 0 to 15) or of the object's kind (bits 16 to 30). The layout is the one SYSCALLS.md documents; an event (a kind
/// with no per-kind rights) refuses every bit of the per-kind range, a VMO the bits that are another kind's, and a process handle MANAGE.
fn rights(lib: &Lib, r: &mut Report) {
    use abi::rights::{ProcessRights, Rights, VmoRights, GENERIC_MASK, KIND_MASK};
    r.expect(
        lib,
        GENERIC_MASK == 0xffff
            && KIND_MASK == 0x7fff_0000
            && Rights::SAME.0 == 1 << 31
            && Rights::DUPLICATE.0 == 1
            && Rights::MANAGE.0 == 1 << 8
            && Rights::INSPECT.0 == 1 << 9
            && ProcessRights::START.bits() == 1 << 16
            && VmoRights::MAP.bits() == 1 << 17,
        "the rights layout is the documented one",
    );
    r.expect(
        lib,
        !Rights::PROCESS.contains(Rights::MANAGE) && Rights::PROCESS.has(ProcessRights::THREADS),
        "MANAGE is no process right",
    );
    let e = lib.call("sys_event_create", [0; 6]);
    r.expect(lib, e.status == 0, "event_create for the rights check");
    let mut all_refused = true;
    for bit in 16..31 {
        let d = lib.call("sys_handle_duplicate", [e.a1, 1 << bit, 0, 0, 0, 0]);
        all_refused &= d.status == Status::AccessDenied.code();
    }
    r.expect(
        lib,
        all_refused,
        "an event handle is refused every bit of the per-kind range",
    );
    let v = lib.call("sys_vmo_create", [4096, 0, 0, 0, 0, 0]);
    r.expect(lib, v.status == 0, "vmo_create for the rights check");
    let foreign = lib.call(
        "sys_handle_duplicate",
        [v.a1, ProcessRights::CLONE_FROM.bits() as usize, 0, 0, 0, 0],
    );
    r.expect(
        lib,
        foreign.status == Status::AccessDenied.code(),
        "a VMO handle is refused a bit of another kind",
    );
    let own = lib.call(
        "sys_handle_duplicate",
        [v.a1, VmoRights::MAP.bits() as usize, 0, 0, 0, 0],
    );
    r.expect(lib, own.status == 0, "a VMO handle keeps its own MAP");
}

/// Versioned `(ptr, size)` records (AC3, P6): `thread_spawn` and `process_start` take theirs as a pointer and a size in a register of its own. A size below the
/// first version or above 4096 is INVALID_ARGS, a set byte past the record the kernel knows is NOT_SUPPORTED, and both come before anything the record says.
fn records(lib: &Lib, r: &mut Report) {
    let zero = [0u64; 8];
    let mut tail = [0u64; 8];
    tail[7] = 1; // the last byte of 64: past both records
    let p = lib.call("sys_process_create", [0; 6]);
    r.expect(lib, p.status == 0, "process_create for the record check");
    let is = |ret: Ret, s: Status| ret.status == s.code();
    for (call, process, first, known) in [
        ("sys_thread_spawn", 0usize, 56usize, 56usize),
        ("sys_process_start", p.a1, 40, 40),
    ] {
        let at = |ptr: usize, size: usize| lib.call(call, [process, ptr, size, 0, 0, 0]);
        let z = zero.as_ptr() as usize;
        r.expect(
            lib,
            is(at(z, first - 1), Status::InvalidArgs),
            "a size below the first version is INVALID_ARGS",
        );
        r.expect(
            lib,
            is(at(z, 0), Status::InvalidArgs),
            "size 0 is INVALID_ARGS",
        );
        r.expect(
            lib,
            is(at(z, 4097), Status::InvalidArgs),
            "a size over 4096 is INVALID_ARGS",
        );
        r.expect(
            lib,
            is(at(8, known), Status::InvalidArgs),
            "a bad pointer is INVALID_ARGS",
        );
        r.expect(
            lib,
            is(at(tail.as_ptr() as usize, 64), Status::NotSupported),
            "a set byte past the known record is NOT_SUPPORTED",
        );
        // a zero record of the known size, or longer with a zero tail, is read: what it says (no entry, no bootstrap handle) is what is refused
        let read = |size: usize| {
            let st = at(z, size).status;
            st != Status::InvalidArgs.code() && st != Status::NotSupported.code()
        };
        r.expect(
            lib,
            read(known) && read(64),
            "the known size, and a longer record with a zero tail, are read",
        );
    }
}

/// The THREAD topic's live thread: it spins until the process ends (the first eight bytes of its record, its state, do not move, and the prefix check
/// compares only those).
extern "C" fn spinner(_: usize) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// `sys_object_get_info(h, topic, buf, buf.len())`.
fn info(lib: &Lib, h: usize, topic: u64, buf: &mut [u8]) -> Ret {
    lib.call(
        "sys_object_get_info",
        [
            h,
            topic as usize,
            buf.as_mut_ptr() as usize,
            buf.len(),
            0,
            0,
        ],
    )
}

/// One introspection call (AC5, P7): the same checks for every (kind, topic). The topic of the handle's own kind gives its whole record (`actual` and
/// `avail` its size), a shorter buffer a prefix with `avail` exact, a size of 0 only `avail`; an unknown topic is INVALID_ARGS, a topic of another kind
/// WRONG_TYPE, a bad pointer INVALID_ARGS; the handle without INSPECT is ACCESS_DENIED for every topic but HANDLE_BASIC, which needs no right. Handle 0
/// is the calling thread for THREAD and BAD_HANDLE for the rest. The job is the one the suite sends on the bootstrap channel (`abi_conformance_passes`);
/// the thread is one of this process's (`spinner`).
fn topics(lib: &Lib, r: &mut Report) {
    use abi::info::{self, HandleBasic, JobInfo, ProcessInfo, ThreadInfo, VmoInfo};
    // the job the suite sends (it is written after the start: wait for it, briefly)
    let now = lib.call("sys_clock_get", [0; 6]).a1;
    lib.call(
        "sys_object_wait",
        [
            r.bootstrap,
            abi::signals::READABLE as usize,
            now + 5_000_000_000,
            0,
            0,
            0,
        ],
    );
    let mut msg = [0u8; 8];
    let mut job = [0u64; 1];
    let got = lib.call(
        "sys_channel_read",
        [
            r.bootstrap,
            msg.as_mut_ptr() as usize,
            8,
            job.as_mut_ptr() as usize,
            1,
            0,
        ],
    );
    r.expect(lib, got.status == 0 && got.a2 == 1, "the suite sent a job");
    let vmo = lib.call("sys_vmo_create", [4096, 0, 0, 0, 0, 0]).a1;
    let process = lib.call("sys_process_create", [0; 6]).a1;
    let event = lib.call("sys_event_create", [0; 6]).a1;
    // a thread of this process that spins until the process ends (a zero record field is its default: the kernel provisions the stack)
    let own_process = lib.call("sys_process_self", [0; 6]).a1;
    let mut spawn = [0u64; 7];
    spawn[0] = spinner as *const () as usize as u64;
    let t = lib.call(
        "sys_thread_spawn",
        [own_process, spawn.as_ptr() as usize, 56, 0, 0, 0],
    );
    r.expect(lib, t.status == 0, "thread_spawn for the THREAD topic");
    let thread = t.a1;
    let kinds = [
        (vmo, info::VMO, VmoInfo::BYTES, info::kind::VMO),
        (
            process,
            info::PROCESS,
            ProcessInfo::BYTES,
            info::kind::PROCESS,
        ),
        (thread, info::THREAD, ThreadInfo::BYTES, info::kind::THREAD),
        (job[0] as usize, info::JOB, JobInfo::BYTES, info::kind::JOB),
        (
            event,
            info::HANDLE_BASIC,
            HandleBasic::BYTES,
            info::kind::EVENT,
        ),
    ];
    let mut buf = [0u8; info::MAX_BYTES];
    let mut short = [0u8; 8];
    for (h, own, bytes, kind) in kinds {
        let is = |ret: Ret, s: Status| ret.status == s.code();
        let whole = info(lib, h, own, &mut buf);
        r.expect(
            lib,
            whole.status == 0 && whole.a1 == bytes && whole.a2 == bytes,
            "the topic of its own kind gives the whole record",
        );
        let first = buf;
        let part = info(lib, h, own, &mut short);
        r.expect(
            lib,
            part.status == 0 && part.a1 == 8 && part.a2 == bytes && short[..] == first[..8],
            "a short buffer gets a prefix, and avail is exact",
        );
        let none = lib.call("sys_object_get_info", [h, own as usize, 0, 0, 0, 0]);
        r.expect(
            lib,
            none.status == 0 && none.a1 == 0 && none.a2 == bytes,
            "a size of 0 gives avail only",
        );
        for topic in [info::TOPICS, u64::MAX] {
            r.expect(
                lib,
                is(info(lib, h, topic, &mut buf), Status::InvalidArgs),
                "an unknown topic is INVALID_ARGS",
            );
        }
        for topic in [info::VMO, info::PROCESS, info::THREAD, info::JOB] {
            if topic != own {
                r.expect(
                    lib,
                    is(info(lib, h, topic, &mut buf), Status::WrongType),
                    "a topic of another kind is WRONG_TYPE",
                );
            }
        }
        r.expect(
            lib,
            is(
                lib.call("sys_object_get_info", [h, own as usize, 8, bytes, 0, 0]),
                Status::InvalidArgs,
            ),
            "a bad pointer is INVALID_ARGS",
        );
        // the basic topic: the kind, and the rights to take INSPECT away from
        let b = info(lib, h, info::HANDLE_BASIC, &mut buf);
        let basic = HandleBasic::from_bytes(&buf);
        r.expect(
            lib,
            b.status == 0 && basic.kind == kind && basic.koid != 0,
            "HANDLE_BASIC names the kind",
        );
        let less = basic.rights as usize & !(abi::rights::Rights::INSPECT.0 as usize);
        let d = lib.call("sys_handle_duplicate", [h, less, 0, 0, 0, 0]);
        r.expect(lib, d.status == 0, "a duplicate without INSPECT");
        let denied = info(lib, d.a1, own, &mut buf);
        r.expect(
            lib,
            if own == info::HANDLE_BASIC {
                denied.status == 0
            } else {
                is(denied, Status::AccessDenied)
            },
            "every topic but HANDLE_BASIC needs INSPECT",
        );
        r.expect(
            lib,
            info(lib, d.a1, info::HANDLE_BASIC, &mut buf).status == 0
                && HandleBasic::from_bytes(&buf).rights == less as u64,
            "HANDLE_BASIC needs no right and reports the handle's rights",
        );
        lib.call("sys_handle_close", [d.a1, 0, 0, 0, 0, 0]);
    }
    // handle 0: the calling thread for THREAD, and no handle for any other topic
    let me = info(lib, 0, info::THREAD, &mut buf);
    let t = ThreadInfo::from_bytes(&buf);
    r.expect(
        lib,
        me.status == 0
            && me.a1 == ThreadInfo::BYTES
            && t.state == info::state::RUNNING
            && t.tid != 0
            && t.base_priority != 0,
        "handle 0 is the calling thread for THREAD",
    );
    for topic in [info::HANDLE_BASIC, info::VMO, info::PROCESS, info::JOB] {
        r.expect(
            lib,
            info(lib, 0, topic, &mut buf).status == Status::BadHandle.code(),
            "handle 0 is no handle for any other topic",
        );
    }
    // KLIM9: MACHINE is handle 0 only and needs no right; the JOB record ends with the limit in force, its room and the depth
    let m = info(lib, 0, info::MACHINE, &mut buf);
    let mi = abi::info::MachineInfo::from_bytes(&buf);
    r.expect(
        lib,
        m.status == 0
            && m.a1 == abi::info::MachineInfo::BYTES
            && mi.ram_pages != 0
            && mi.commit_limit != 0
            && mi.commit_room <= mi.commit_limit
            && mi.harts_online >= 1,
        "handle 0 reads the machine for MACHINE",
    );
    for h in [vmo, process, event, thread, job[0] as usize] {
        r.expect(
            lib,
            info(lib, h, info::MACHINE, &mut buf).status == Status::InvalidArgs.code(),
            "MACHINE takes no handle but 0",
        );
    }
    let jr = info(lib, job[0] as usize, info::JOB, &mut buf);
    let ji = JobInfo::from_bytes(&buf);
    r.expect(
        lib,
        jr.status == 0
            && ji.depth >= 1
            && ji.pages_in_force <= mi.commit_limit
            && ji.pages_in_force <= ji.pages_limit
            && ji.pages_room <= ji.pages_in_force,
        "JOB reads the page limit in force, its room and the depth",
    );
    for h in [vmo, process, event, thread, own_process, job[0] as usize] {
        lib.call("sys_handle_close", [h, 0, 0, 0, 0, 0]);
    }
}

/// Display names (OF6, NM1): the NAME topic and `object_set_name`, and the rule that no other call takes a name.
fn names(lib: &Lib, r: &mut Report) {
    use abi::info::{self, NameInfo};
    // the only call with a name argument is `object_set_name` (the docs check holds SYSCALLS.md's argument column to the same list)
    r.expect(
        lib,
        abi::name::NAME_ARGUMENT == ["OBJECT_SET_NAME"]
            && abi::name::NAME_ARGUMENT
                .iter()
                .all(|n| abi::syscall::TABLE.iter().any(|&(t, _)| t == *n)),
        "no call but object_set_name has a name argument",
    );
    let vmo = lib.call("sys_vmo_create", [4096, 0, 0, 0, 0, 0]).a1;
    let process = lib.call("sys_process_create", [0; 6]).a1;
    let event = lib.call("sys_event_create", [0; 6]).a1;
    let set = |h: usize, n: &[u8]| {
        lib.call(
            "sys_object_set_name",
            [h, n.as_ptr() as usize, n.len(), 0, 0, 0],
        )
    };
    let mut buf = [0u8; NameInfo::BYTES];
    let is = |ret: Ret, s: Status| ret.status == s.code();
    for h in [vmo, process] {
        let first = info(lib, h, info::NAME, &mut buf);
        r.expect(
            lib,
            first.status == 0
                && first.a1 == NameInfo::BYTES
                && first.a2 == NameInfo::BYTES
                && NameInfo::from_bytes(&buf).as_bytes().is_empty(),
            "a name is empty until it is set",
        );
        r.expect(lib, set(h, b"abc").status == 0, "a name is set");
        info(lib, h, info::NAME, &mut buf);
        r.expect(
            lib,
            NameInfo::from_bytes(&buf).as_bytes() == b"abc",
            "the NAME topic reads the name back",
        );
        // each refusal leaves the old name
        let long = [b'x'; abi::name::MAX_BYTES + 1];
        for bad in [&long[..], b"a\nb", b"\xff", b"a\x7fb", b"a\xc2\x85b"] {
            r.expect(
                lib,
                is(set(h, bad), Status::InvalidArgs),
                "a name that is too long, has a control character or is not UTF-8 is INVALID_ARGS",
            );
        }
        r.expect(
            lib,
            is(
                lib.call("sys_object_set_name", [h, 8, 3, 0, 0, 0]),
                Status::InvalidArgs,
            ),
            "a bad name pointer is INVALID_ARGS",
        );
        info(lib, h, info::NAME, &mut buf);
        r.expect(
            lib,
            NameInfo::from_bytes(&buf).as_bytes() == b"abc",
            "a refused name leaves the old one",
        );
        let full = [b'y'; abi::name::MAX_BYTES];
        r.expect(
            lib,
            set(h, &full).status == 0,
            "a name of 32 bytes is valid",
        );
        r.expect(lib, set(h, b"").status == 0, "the empty name is valid");
        info(lib, h, info::NAME, &mut buf);
        r.expect(
            lib,
            NameInfo::from_bytes(&buf).as_bytes().is_empty(),
            "the empty name clears it",
        );
        // without SET_NAME, ACCESS_DENIED; without INSPECT the topic is
        let basic = {
            let mut bb = [0u8; info::HandleBasic::BYTES];
            info(lib, h, info::HANDLE_BASIC, &mut bb);
            info::HandleBasic::from_bytes(&bb).rights as usize
        };
        let no_set = lib.call(
            "sys_handle_duplicate",
            [
                h,
                basic & !(abi::rights::Rights::SET_NAME.0 as usize),
                0,
                0,
                0,
                0,
            ],
        );
        r.expect(
            lib,
            no_set.status == 0 && is(set(no_set.a1, b"z"), Status::AccessDenied),
            "object_set_name needs SET_NAME",
        );
        lib.call("sys_handle_close", [no_set.a1, 0, 0, 0, 0, 0]);
    }
    r.expect(
        lib,
        is(set(event, b"e"), Status::WrongType)
            && is(info(lib, event, info::NAME, &mut buf), Status::WrongType),
        "an object with no name is WRONG_TYPE",
    );
    r.expect(
        lib,
        is(set(usize::MAX >> 8, b"e"), Status::BadHandle),
        "no handle is BAD_HANDLE",
    );
    // handle 0 is the calling thread, for the call and for the topic
    r.expect(
        lib,
        set(0, b"conformance").status == 0,
        "handle 0 names the calling thread",
    );
    info(lib, 0, info::NAME, &mut buf);
    r.expect(
        lib,
        NameInfo::from_bytes(&buf).as_bytes() == b"conformance",
        "handle 0 reads the calling thread's name",
    );
    for h in [vmo, process, event] {
        lib.call("sys_handle_close", [h, 0, 0, 0, 0, 0]);
    }
}

/// The mapping record and the instruction-cache call (T208): `process_map_info` is a versioned `(ptr, size)` record carrying the VMO's koid, flags and committed
/// pages, and `process_sync_icache` takes a range of the user half.
fn mappings(lib: &Lib, r: &mut Report) {
    use abi::info::{self, HandleBasic, MapInfo};
    let invalid = Status::InvalidArgs.code();
    let me = lib.call("sys_process_self", [0; 6]).a1;
    let vmo = lib.call("sys_vmo_create", [4 * 4096, 0, 0, 0, 0, 0]).a1;
    let m = lib.call(
        "sys_process_map",
        [
            me,
            vmo,
            0,
            0,
            4 * 4096,
            3 | abi::map_flags::ANYWHERE as usize,
        ],
    );
    r.expect(
        lib,
        m.status == 0,
        "process_map ANYWHERE for the mapping record",
    );
    let at = m.a1;
    let mut basic = [0u8; HandleBasic::BYTES];
    info(lib, vmo, info::HANDLE_BASIC, &mut basic);
    let koid = HandleBasic::from_bytes(&basic).koid;
    unsafe { core::ptr::write_volatile(at as *mut u8, 1) }; // (a page committed)
    let mut rec = [0u8; MapInfo::BYTES];
    let call = |buf: &mut [u8], size: usize, vaddr: usize| {
        lib.call(
            "sys_process_map_info",
            [me, vaddr, buf.as_mut_ptr() as usize, size, 0, 0],
        )
    };
    let got = call(&mut rec, MapInfo::BYTES, at);
    let i = MapInfo::from_bytes(&rec);
    r.expect(
        lib,
        got.status == 0 && got.a2 == MapInfo::BYTES,
        "process_map_info answers the record's size in a2",
    );
    r.expect(
        lib,
        i.base == at as u64
            && i.length == 4 * 4096
            && i.perms == 3
            && i.vmo_offset == 0
            && i.committed_pages == 1,
        "process_map_info: base, length, permissions, offset and one committed page",
    );
    r.expect(
        lib,
        i.vmo_koid == koid && koid != 0,
        "process_map_info carries the VMO's koid, as HANDLE_BASIC reports it",
    );
    r.expect(lib, i.flags == 0, "an ordinary mapping has no flag");
    lib.call("sys_process_protect", [me, at, 4096, 0, 0, 0]);
    let mut rec2 = [0u8; MapInfo::BYTES];
    call(&mut rec2, MapInfo::BYTES, at);
    r.expect(
        lib,
        MapInfo::from_bytes(&rec2).flags == abi::map_info_flags::GUARD
            && MapInfo::from_bytes(&rec2).perms == 0
            && MapInfo::from_bytes(&rec2).vmo_koid == koid,
        "a range protected with none is a guard, of the same object",
    );
    // the sizes: a prefix of the record, and the rest of the buffer untouched; below one word and above 4096 INVALID_ARGS
    let mut buf = [0xa5u8; 4096];
    let w = call(&mut buf, 8, at);
    r.expect(
        lib,
        w.status == 0 && w.a2 == 8 && buf[..8] == rec2[..8] && buf[8] == 0xa5,
        "process_map_info with a buffer of one word writes one word",
    );
    let long = call(&mut buf, 4096, at);
    r.expect(
        lib,
        long.status == 0 && long.a2 == MapInfo::BYTES && buf[MapInfo::BYTES] == 0xa5,
        "process_map_info with a longer buffer writes the record and leaves the rest",
    );
    for size in [0usize, 7, 4097] {
        r.expect(
            lib,
            call(&mut buf, size, at).status == invalid,
            "process_map_info with a size below 8 or above 4096 is INVALID_ARGS",
        );
    }
    r.expect(
        lib,
        lib.call("sys_process_map_info", [me, at, 8, 64, 0, 0])
            .status
            == invalid,
        "process_map_info with a bad buffer is INVALID_ARGS",
    );
    // process_sync_icache: the range is non-empty and in the user half (mapped or not); the handle is a process with MAP_INTO
    r.expect(
        lib,
        lib.call("sys_process_sync_icache", [me, at, 4096, 0, 0, 0])
            .status
            == 0,
        "process_sync_icache of a range",
    );
    for (vaddr, len) in [
        (at, 0usize),
        (0, 4096),
        (usize::MAX - 4095, 8192),
        (at, usize::MAX),
    ] {
        r.expect(
            lib,
            lib.call("sys_process_sync_icache", [me, vaddr, len, 0, 0, 0])
                .status
                == invalid,
            "process_sync_icache of an empty range or one outside the user half is INVALID_ARGS",
        );
    }
    r.expect(
        lib,
        lib.call("sys_process_sync_icache", [vmo, at, 4096, 0, 0, 0])
            .status
            == Status::WrongType.code()
            && lib
                .call(
                    "sys_process_sync_icache",
                    [usize::MAX >> 8, at, 4096, 0, 0, 0],
                )
                .status
                == Status::BadHandle.code(),
        "process_sync_icache: a handle that is not a process is WRONG_TYPE, none is BAD_HANDLE",
    );
    lib.call("sys_process_unmap", [me, at, 4 * 4096, 0, 0, 0]);
    lib.call("sys_handle_close", [vmo, 0, 0, 0, 0, 0]);
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    exit_raw(101)
}
