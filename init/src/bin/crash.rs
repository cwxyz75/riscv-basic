//! A user program that misbehaves on purpose (S3b): the kernel must end it, with the right
//! exit code, and keep running. The behaviour is chosen by the start argument in `a0`.
#![no_std]
#![no_main]
extern crate alloc;

use core::arch::asm;
#[path = "../storm_pattern.rs"]
mod storm_pattern;
use storm_pattern::{msg_byte, msg_len, stream_byte};

#[no_mangle]
pub fn app_main() -> i32 {
    match rt::start_arg() {
        1 => {
            // store into kernel memory: the direct map (read-write for the kernel, but with
            // no user bit, so only the U bit stands between this store and kernel RAM)
            // SAFETY: deliberately invalid; the kernel must refuse and end this process.
            unsafe { core::ptr::write_volatile(0xffff_ffc0_8800_0000usize as *mut u64, 1) };
        }
        2 => {
            // load from kernel memory
            // SAFETY: as above.
            let v = unsafe { core::ptr::read_volatile(0xffff_ffff_8020_0000usize as *const u64) };
            return v as i32;
        }
        3 => {
            // store into my own (read-only, executable) text
            // SAFETY: as above.
            unsafe { core::ptr::write_volatile(app_main as *const () as *mut u8, 0) };
        }
        4 => {
            // jump into non-executable data
            static DATA: [u32; 4] = [0; 4];
            // SAFETY: as above.
            unsafe { asm!("jr {}", in(reg) DATA.as_ptr() as usize) };
        }
        144 => {
            // T257: say it is ready (its start-up done: its vector state, charged at its first vector instruction, is charged by now; a later
            // lazy charge is waited out by the parent or refused at the limit), wait until the bootstrap channel has a message (the parent sets
            // the job's limits first; nothing is read, so nothing more is charged), then an instruction user mode may not run
            rt::sys::channel_write(rt::BOOTSTRAP, b"r".as_ptr(), 1, core::ptr::null(), 0);
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX);
            // SAFETY: deliberately invalid; the kernel must stop this thread for its exception channel.
            unsafe { asm!("csrr t0, sstatus") };
        }
        87 => {
            // T384: a program whose job gets the code-creation policy (`MAKE_EXEC`) after it started: it says it is ready, and for every message it is sent (the first
            // carries a VMO handle, which it keeps) it writes one byte into that VMO with `vmo_write` and answers the call's status as four bytes
            rt::sys::channel_write(rt::BOOTSTRAP, b"r".as_ptr(), 1, core::ptr::null(), 0);
            let mut vmo = 0u64;
            loop {
                rt::sys::object_wait(
                    rt::BOOTSTRAP,
                    rt::abi::signals::READABLE | rt::abi::signals::PEER_CLOSED,
                    u64::MAX,
                );
                let (mut byte, mut got) = ([0u8; 1], [0u64; 1]);
                let r =
                    rt::sys::channel_read(rt::BOOTSTRAP, byte.as_mut_ptr(), 1, got.as_mut_ptr(), 1);
                if r.status != 0 {
                    return 100;
                }
                if r.a2 == 1 {
                    vmo = got[0];
                }
                // (STR6: `S` writes 68 KiB (a chunk and a page) through the stream and answers the status, then the count it moved as eight bytes)
                if byte[0] == b'S' {
                    let w = rt::sys::stream_xfer(
                        vmo,
                        true,
                        core::ptr::addr_of_mut!(WD_BUF) as *mut u8,
                        69632,
                        0,
                    );
                    let answer = w.status.to_le_bytes();
                    rt::sys::channel_write(rt::BOOTSTRAP, answer.as_ptr(), 4, core::ptr::null(), 0);
                    let count = (w.a1 as u64).to_le_bytes();
                    rt::sys::channel_write(rt::BOOTSTRAP, count.as_ptr(), 8, core::ptr::null(), 0);
                    continue;
                }
                // (STR25: `q` is `s` that answers the status and then `a2`, the one bit of the refusal, as eight bytes)
                if byte[0] == b'q' {
                    let w = rt::sys::stream_xfer(vmo, true, b"w".as_ptr() as *mut u8, 1, 0);
                    let answer = w.status.to_le_bytes();
                    rt::sys::channel_write(rt::BOOTSTRAP, answer.as_ptr(), 4, core::ptr::null(), 0);
                    let a2 = (w.a2 as u64).to_le_bytes();
                    rt::sys::channel_write(rt::BOOTSTRAP, a2.as_ptr(), 8, core::ptr::null(), 0);
                    continue;
                }
                // (STR1: a message whose byte is `s` is written to the handle as a stream, with `stream_writev`, at offset 0)
                let w = if byte[0] == b's' {
                    rt::sys::stream_xfer(vmo, true, byte.as_ptr() as *mut u8, 1, 0)
                } else {
                    rt::sys::vmo_write(vmo, 0, byte.as_ptr(), 1)
                };
                let answer = w.status.to_le_bytes();
                rt::sys::channel_write(rt::BOOTSTRAP, answer.as_ptr(), 4, core::ptr::null(), 0);
            }
        }
        89 => {
            // T394: a writer of one call. It says it is ready; the message `B` and eight bytes (a length) carries one handle, a file's stream; it writes the length from a buffer of its own heap to offset 0 of the
            // stream in one call: the call asks the server for leave and waits for the grant (the server may be stopped), so a kill finds it there.
            rt::sys::channel_write(rt::BOOTSTRAP, b"r".as_ptr(), 1, core::ptr::null(), 0);
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX);
            let (mut msg, mut got) = ([0u8; 9], [0u64; 1]);
            let r = rt::sys::channel_read(rt::BOOTSTRAP, msg.as_mut_ptr(), 9, got.as_mut_ptr(), 1);
            if r.status != 0 || r.a2 != 1 || msg[0] != b'B' {
                return -1;
            }
            let n = u64::from_le_bytes(msg[1..9].try_into().unwrap_or([0; 8])) as usize;
            let buf = alloc::vec![0x5au8; n];
            let r = rt::sys::stream_xfer(got[0], true, buf.as_ptr() as *mut u8, n, 0);
            return r.status;
        }
        88 => {
            // STR10: a writer of a file that a file server serves, in a job with a limit of its own: it says it is ready; the first message (`F`) carries the file's connection and its stream, which it
            // keeps as an `Fs`; each `W` and eight bytes (little-endian) is a length, written from offset 0 in pieces of 64 KiB with the file library's `write_all` (which asks the server to
            // make room when the job's limit or the server's budget refuses a piece), and the answer is the status of the write, as four bytes, then the milliseconds it took, as eight, then `rt::fs::room_stats` (four words)
            rt::sys::channel_write(rt::BOOTSTRAP, b"r".as_ptr(), 1, core::ptr::null(), 0);
            let mut fs = rt::fs::Fs::new(0);
            loop {
                rt::sys::object_wait(
                    rt::BOOTSTRAP,
                    rt::abi::signals::READABLE | rt::abi::signals::PEER_CLOSED,
                    u64::MAX,
                );
                let (mut msg, mut got) = ([0u8; 9], [0u64; 2]);
                let r =
                    rt::sys::channel_read(rt::BOOTSTRAP, msg.as_mut_ptr(), 9, got.as_mut_ptr(), 2);
                if r.status != 0 {
                    return 100;
                }
                if msg[0] == b'F' && r.a2 == 2 {
                    fs = rt::fs::Fs::with_stream(got[0], got[1]);
                    continue;
                }
                if msg[0] == b'W' && r.a1 == 9 {
                    let n = u64::from_le_bytes(msg[1..9].try_into().unwrap_or([0; 8])) as usize;
                    let start = 0usize;
                    let t0 = rt::sys::clock_get();
                    let mut buf = alloc::vec![0u8; 64 * 1024];
                    let mut off = start;
                    let mut status = 0i32;
                    while off < start + n {
                        let k = (start + n - off).min(buf.len());
                        for (j, b) in buf[..k].iter_mut().enumerate() {
                            let i = off + j;
                            *b = (i * 13 + i / 251) as u8;
                        }
                        if let Err(e) = fs.write_all(off as u64, &buf[..k]) {
                            status = match e {
                                rt::fs::FsError::Status(s) => s,
                                _ => -1,
                            };
                            break;
                        }
                        off += k;
                    }
                    let answer = status.to_le_bytes();
                    rt::sys::channel_write(rt::BOOTSTRAP, answer.as_ptr(), 4, core::ptr::null(), 0);
                    let ms = (rt::sys::clock_get() - t0).to_le_bytes();
                    rt::sys::channel_write(rt::BOOTSTRAP, ms.as_ptr(), 8, core::ptr::null(), 0);
                    // (then what this process's rooms did: refusals for the budget and for the limit, requests made, ms waited in them)
                    let st = rt::fs::room_stats();
                    let mut words = [0u8; 32];
                    for (i, v) in [
                        st.budget_refusals,
                        st.quota_refusals,
                        st.asked,
                        st.waited_ms,
                    ]
                    .iter()
                    .enumerate()
                    {
                        words[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
                    }
                    rt::sys::channel_write(rt::BOOTSTRAP, words.as_ptr(), 32, core::ptr::null(), 0);
                }
            }
        }
        5 => {
            // an instruction user mode may not run
            // SAFETY: as above.
            unsafe { asm!("csrr t0, sstatus") };
        }
        6 => {
            // jump to an address nothing maps (the last page of the user half: above the stack arena nothing is placed, T272)
            // SAFETY: as above.
            unsafe { asm!("jr {}", in(reg) rt::abi::user::TOP as usize - 4096) };
        }
        7 => {
            // load through the null pointer
            // SAFETY: as above.
            let v = unsafe { core::ptr::read_volatile(core::ptr::null::<u64>()) };
            return v as i32;
        }
        8 => {
            // exit normally with a chosen code
            return 42;
        }
        86 => {
            // OF1: the program ends holding armed timers, one of them bound to a port and one periodic: what it held goes with it (the suite checks that the job
            // it ran in has no object, and no timer fires afterwards)
            let port = rt::sys::port_create().a1 as u64;
            let soon = rt::sys::clock_ns() + 20_000_000;
            let mut ok = true;
            for i in 0..3u64 {
                let t = rt::sys::timer_create();
                ok &= t.status == 0
                    && rt::sys::timer_set(t.a1 as u64, soon, i * 5_000_000, 0).status == 0;
                if i == 1 {
                    ok &= rt::sys::port_bind(port, t.a1 as u64, rt::abi::signals::SIGNALED, 1)
                        .status
                        == 0;
                }
            }
            return i32::from(!ok);
        }
        85 => {
            // AC4: the program runs in a job whose creation policy denies channels and sockets (and not ports): its own job is job 0, and the policy binds it;
            // exit code 0 when channel_create and socket_create are refused with ACCESS_DENIED and port_create is made
            let denied = rt::abi::status::Status::AccessDenied as i32;
            let c = rt::sys::channel_create();
            let k = rt::sys::socket_create();
            let p = rt::sys::port_create();
            let ok = c.status == denied
                && k.status == denied
                && p.status == 0
                && rt::sys::channel_create_in(0).status == denied;
            return i32::from(!ok);
        }
        84 => {
            // AB8: a system call from the program's own text, not from the system library: an illegal instruction (the process ends with
            // -1002); were it let through, the process would exit with 5
            // SAFETY: the `ecall` is meant to be refused; with the check off it is `process_exit(5)`.
            unsafe {
                asm!("ecall", in("a7") rt::abi::syscall::PROCESS_EXIT, in("a0") 5usize, options(noreturn))
            };
        }
        83 => {
            // HD4: a program started with no startup message has no debug resource: it cannot write a verdict line to the console, and no
            // call gives it one (AC1; exit code 0: the write is refused as it should be)
            let w = rt::sys::debug_write(b"##TEST forged_by_a_confined_child PASS");
            // and what it does hold, its bootstrap channel, is no root of any kind
            let b = rt::BOOTSTRAP;
            let wrong = rt::abi::status::Status::WrongType as i32;
            let ok = w.status == rt::abi::status::Status::BadHandle as i32
                && rt::sys::job_usage(b, rt::sys::Reading::Processes).status == wrong
                && rt::sys::resource_dtb(b).status == wrong
                && rt::syscall(rt::abi::syscall::DEBUG_STAT, [b as usize, 0, 0, 0, 0, 0]).status
                    == wrong;
            return i32::from(!ok);
        }
        10 => {
            // jump into kernel text
            // SAFETY: as above.
            unsafe { asm!("jr {}", in(reg) 0xffff_ffff_8020_0000usize) };
        }
        11 => {
            // the stack pointer points into the kernel when the trap happens: the kernel must
            // not touch it (it must switch stacks), and the syscall must still work
            // SAFETY: `ecall` with sp pointing at kernel memory; the program uses no stack
            // until it exits, and the exit code (7) proves the syscall ran.
            unsafe {
                asm!("mv sp, {k}", "li a0, 7", "jr t1", k = in(reg) 0xffff_ffff_8020_0000usize, in("t1") rt::library::entry(rt::abi::syscall::PROCESS_EXIT), options(noreturn))
            };
        }
        12 => {
            // run off the bottom of the stack into the guard page
            fn down(n: usize) -> usize {
                if n == usize::MAX {
                    return 0; // never reached; keeps the recursion from being provably endless
                }
                let pad = [n as u8; 4096];
                core::hint::black_box(&pad);
                down(n + 1) + core::hint::black_box(pad[n % 4096]) as usize
            }
            return down(0) as i32;
        }
        14 => {
            // a polite child: wait for one message on the bootstrap channel, echo it back
            // reversed, exit with 3
            let mut buf = [0u8; 64];
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX);
            let r = rt::sys::channel_read(
                rt::BOOTSTRAP,
                buf.as_mut_ptr(),
                64,
                core::ptr::null_mut(),
                0,
            );
            if r.status != 0 {
                return 100;
            }
            buf[..r.a1].reverse();
            rt::sys::channel_write(rt::BOOTSTRAP, buf.as_ptr(), r.a1, core::ptr::null(), 0);
            return 3;
        }
        3100 => {
            // T284 (`user_threads_run_in_parallel`): say that the spin is reached (`debug_stat` 455), then spin as 15 does
            if let Ok(env) = rt::startup::read() {
                rt::roots::take_from(&env);
            }
            rt::sys::debug_stat(455);
            loop {
                core::hint::spin_loop();
            }
        }
        15 => {
            // spin forever in user mode (only a kill ends this)
            loop {
                core::hint::spin_loop();
            }
        }
        3010 => {
            // NR3: a supplier with a pager of its own to supply (the suite's): 4 MiB (1024 pages) from the source to the destination, answering with the call's status as its exit code
            // (the suite kills it while it waits). STR22: a pager's VMO cannot be sent, so the suite made this process and cloned its handle table into it
            // (`process_clone_handles`, started with NO_BOOTSTRAP: the same values), and mapped a page at `0x7e0_0000` that holds the values `[pager, destination, source]` (a handle's value
            // is 64 bits, so it cannot ride in the start argument)
            let mut msg = [0u8; 24];
            for (i, b) in msg.iter_mut().enumerate() {
                // SAFETY: the suite mapped a readable page of 4096 bytes there before it started this process.
                *b = unsafe { core::ptr::read_volatile((0x7e0_0000 + i) as *const u8) };
            }
            let word =
                |i: usize| u64::from_le_bytes(msg[i * 8..i * 8 + 8].try_into().unwrap_or([0; 8]));
            return rt::sys::pager_supply(word(0), word(1), 0, 1024 * 4096, word(2), 0).status;
        }
        80 => {
            // spin calling `clock_get` (L12c: a hart running this should take no big kernel lock for it)
            loop {
                core::hint::black_box(rt::sys::clock_get());
            }
        }
        82 => {
            // spin calling `futex_wake` on a word nobody sleeps on (L14)
            static WORD: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            loop {
                let _ = rt::sys::futex_wake(WORD.as_ptr(), 1);
            }
        }
        81 => {
            // spin calling `thread_yield` (L12c)
            loop {
                let _ = rt::sys::thread_yield();
            }
        }
        3001..=3002 => {
            // T244: a thread started at the entry reads the argument it was started with, whichever other thread entered after it. Each of the
            // two threads reads its own, waits until both have arrived (so the other's start-up has run), reads again, and ends with its
            // own number if the two reads agree and 99 if they do not.
            use core::sync::atomic::{AtomicU32, Ordering};
            static ARRIVED: AtomicU32 = AtomicU32::new(0);
            let first = rt::start_arg();
            ARRIVED.fetch_add(1, Ordering::SeqCst);
            let until = rt::sys::clock_get() + 2000;
            while ARRIVED.load(Ordering::SeqCst) < 2 && rt::sys::clock_get() < until {
                rt::sys::thread_yield();
            }
            let again = rt::start_arg();
            rt::sys::thread_exit(if first == again && first > 3000 {
                (first - 3000) as i32
            } else {
                99
            })
        }
        160 => {
            // OLF1 (P5): the only thread waits for its parent's word, then ends, as the parent spawns into the process
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX);
            rt::sys::thread_exit(0);
        }
        168 => rt::sys::thread_exit(0),
        16 => {
            // block forever in a wait (only a kill ends this)
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::USER_MASK, u64::MAX);
            return 9;
        }
        17 => {
            // a spinning second thread; the first thread leaves, the process lives on
            spawn(spin_forever, 0);
            rt::sys::thread_exit(5);
        }
        18 => {
            // a second thread ends the whole process with exit(9) after a short wait; the first
            // thread spins and is stopped by it
            spawn(exit_soon, 0);
            loop {
                core::hint::spin_loop();
            }
        }
        19 => {
            // a second thread faults (null load): the whole process dies with the fault code
            spawn(fault, 0);
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::USER_MASK, u64::MAX);
            return 9;
        }
        20 => {
            // a second thread exits with 4; the first waits for it, checks what it left, then
            // exits with 6, the last thread's code and so the process's
            let h = spawn(thread_exit_four, 0);
            let r = rt::sys::object_wait(h, rt::abi::signals::TERMINATED, u64::MAX);
            if r.status != 0 || rt::sys::thread_exit_code(h).a1 != 4 {
                return 100;
            }
            rt::sys::thread_exit(6);
        }
        21 => {
            // hog: seven spinning threads (a test starts many of these)
            for _ in 0..7 {
                spawn(spin_forever, 0);
            }
            loop {
                core::hint::spin_loop();
            }
        }
        25 => {
            // block forever while the parent adds a thread on a stack it mapped ANYWHERE
            // (`child_with_a_ready_exit_thread`). This used to touch 4 pages at the fixed
            // 0x20_0000_0000 first, which since HD2 nobody maps: a child the parent was slow to
            // kill would have faulted there (T272).
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::USER_MASK, u64::MAX);
            return 9;
        }
        121 => return hostile_driver(),
        26 => {
            // take a socket end from the bootstrap channel and drain it to the end of the
            // stream; the exit code is how many bytes arrived
            use rt::abi::status::Status;
            let mut hbuf = [0u64; 1];
            let mut mbuf = [0u8; 8];
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX);
            let r =
                rt::sys::channel_read(rt::BOOTSTRAP, mbuf.as_mut_ptr(), 8, hbuf.as_mut_ptr(), 1);
            if r.status != 0 || r.a2 != 1 {
                return 100;
            }
            let h = hbuf[0];
            let mut total = 0usize;
            let mut buf = [0u8; 64];
            loop {
                let r = rt::sys::socket_read(h, buf.as_mut_ptr(), 64);
                match r.status() {
                    Some(Status::Ok) => total += r.a1,
                    Some(Status::PeerClosed) => break,
                    Some(Status::ShouldWait) => {
                        rt::sys::object_wait(
                            h,
                            rt::abi::signals::READABLE | rt::abi::signals::PEER_CLOSED,
                            u64::MAX,
                        );
                    }
                    _ => return 101,
                }
            }
            return total as i32;
        }
        27 => {
            // wait on a port with nothing bound, forever (only a kill ends this)
            let port = rt::sys::port_create().a1 as u64;
            rt::sys::port_wait(port, u64::MAX);
            return 9;
        }
        22 => {
            // threads created but perhaps not yet run when the whole process exits
            for _ in 0..3 {
                spawn(spin_forever, 0);
            }
            rt::sys::exit(3);
        }
        23 => {
            // the first thread leaves at once; the process lives until the second ends
            // (the second thread waits a little first: with several harts it could otherwise end
            // before this one, and then *this* one would be the last thread and set the code)
            spawn(exit_eight_late, 0);
            rt::sys::thread_exit(1);
        }
        24 => {
            // create short-lived threads in a loop until killed
            let me = rt::sys::process_self().a1 as u64;
            let top = core::ptr::addr_of_mut!(STACK) as u64 + 8192;
            loop {
                let r =
                    rt::sys::thread_on_stack(me, exit_eight as *const () as usize as u64, top, 0);
                if r.status == 0 {
                    rt::sys::handle_close(r.a1 as u64);
                }
            }
        }
        101 => {
            // MM7: a guard page: protect the second of two pages read-only, then write it: a clean fault ends the process
            let me = rt::sys::process_self().a1 as u64;
            let v = rt::sys::vmo_create(2);
            if v.status != 0 {
                return -1;
            }
            const BASE: usize = 0x560_0000;
            if rt::sys::process_map(me, v.a1 as u64, BASE as u64, 0, 2 * 4096, 3).status != 0 {
                return -2;
            }
            // SAFETY: both pages are mapped read-write in this process.
            unsafe { core::ptr::write_volatile((BASE + 4096) as *mut u8, 1) };
            if rt::sys::process_protect(me, (BASE + 4096) as u64, 4096, 1).status != 0 {
                return -3;
            }
            // SAFETY: deliberately a write to a page that is read-only now: the kernel must refuse and end this process.
            unsafe { core::ptr::write_volatile((BASE + 4096) as *mut u8, 2) };
            return 0;
        }
        143 => {
            // T306: a guard range (NT's PAGE_NOACCESS): 4096 pages of a RESERVE VMO mapped with no permissions, in a job that could not pay for
            // a few of them, then a store into it: an exception (the parent is the handler), never a commit. A failure before it is a code.
            let me = rt::sys::process_self().a1 as u64;
            let v = rt::sys::vmo_create_flags(4096, 0, rt::abi::vmo_flags::RESERVE);
            if v.status != 0 {
                return -1;
            }
            const BASE: usize = 0x560_0000;
            if rt::sys::process_map(me, v.a1 as u64, BASE as u64, 0, 4096 * 4096, 0).status != 0 {
                return -2;
            }
            // SAFETY: deliberately a store to a page with no access: the kernel must refuse it and hand the thread to the handler.
            unsafe { core::ptr::write_volatile((BASE + 7 * 4096) as *mut u8, 1) };
            return 0;
        }
        111 => {
            // T297: a RESERVE VMO: a page the process committed is there to be written, and a page nobody committed is not: a clean fault ends the
            // process (exit code -1001), at the second write; a failure before it is a different code.
            let me = rt::sys::process_self().a1 as u64;
            let v = rt::sys::vmo_create_flags(4, 0, rt::abi::vmo_flags::RESERVE);
            if v.status != 0 {
                return -1;
            }
            let v = v.a1 as u64;
            const BASE: usize = 0x560_0000;
            if rt::sys::process_map(me, v, BASE as u64, 0, 4 * 4096, 3).status != 0 {
                return -2;
            }
            if rt::sys::vmo_commit(v, 0, 4096).status != 0 {
                return -3;
            }
            // SAFETY: the first page is mapped read-write in this process, and committed.
            unsafe { core::ptr::write_volatile(BASE as *mut u8, 1) };
            // SAFETY: deliberately a write to a page nobody committed: the kernel must refuse and end this process.
            unsafe { core::ptr::write_volatile((BASE + 4096) as *mut u8, 2) };
            return 0;
        }
        9110 => {
            // AVR2: a process that makes 40 read requests of a pager's VMO (its pages are not supplied) in its own job, says "r" and waits to be killed:
            // the requests' handles go with the process, and every request is cancelled and freed.
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX);
            let mut m = [0u8; 8];
            let mut h = [0u64; 1];
            let r = rt::sys::channel_read(rt::BOOTSTRAP, m.as_mut_ptr(), 8, h.as_mut_ptr(), 1);
            if r.status != 0 || r.a2 != 1 {
                return -1;
            }
            for i in 0..40u64 {
                if rt::sys::vmo_read_async(h[0], (i % 16) * 4096, 4096, 0).status != 0 {
                    return -2;
                }
            }
            if rt::sys::channel_write(rt::BOOTSTRAP, b"r".as_ptr(), 1, core::ptr::null(), 0).status
                != 0
            {
                return -3;
            }
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::PEER_CLOSED, u64::MAX);
            return 0;
        }
        110 => {
            // MM9: a reader of a pager's VMO. The parent sends the VMO; map it and read a byte of page 3 (which waits for the pager), and
            // exit with that byte.
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX);
            let mut m = [0u8; 8];
            let mut h = [0u64; 1];
            let r = rt::sys::channel_read(rt::BOOTSTRAP, m.as_mut_ptr(), 8, h.as_mut_ptr(), 1);
            if r.status != 0 || r.a2 != 1 {
                return -1;
            }
            let me = rt::sys::process_self().a1 as u64;
            const BASE: usize = 0x560_0000;
            // (STR21: the VMO is a pager's, and this reader means to wait for the pager)
            if rt::sys::process_map(
                me,
                h[0],
                BASE as u64,
                0,
                16 * 4096,
                3 | rt::abi::map_flags::MAY_WAIT,
            )
            .status
                != 0
            {
                return -2;
            }
            // SAFETY: the 16 pages are mapped read-write in this process; the read waits for the pager to supply page 3.
            let b = unsafe { core::ptr::read_volatile((BASE + 3 * 4096 + 16) as *const u8) };
            return i32::from(b);
        }
        100 => {
            // MM6: shrink a resizable VMO under a mapping, then touch the part that went: a clean fault, the process ends
            let me = rt::sys::process_self().a1 as u64;
            let v = rt::sys::vmo_create_flags(8, 0, 1);
            if v.status != 0 {
                return -1;
            }
            let v = v.a1 as u64;
            const BASE: usize = 0x540_0000;
            if rt::sys::process_map(me, v, BASE as u64, 0, 8 * 4096, 3).status != 0 {
                return -2;
            }
            // SAFETY: the pages are mapped read-write in this process.
            unsafe { core::ptr::write_volatile((BASE + 6 * 4096) as *mut u8, 1) };
            if rt::sys::vmo_set_size(v, 4 * 4096).status != 0 {
                return -3;
            }
            // SAFETY: deliberately past the shrunk VMO's end: the kernel must refuse and end this process.
            unsafe { core::ptr::write_volatile((BASE + 6 * 4096) as *mut u8, 2) };
            return 0;
        }
        99 => {
            // MM5: kernel memory until the job says no. Make events and duplicate handles (every one an object body and a handle-table slot
            // the kernel holds for this process) until the job's kernel-byte limit refuses, then stay alive for the parent to measure.
            let ev = rt::sys::event_create();
            if ev.status != 0 {
                return -1;
            }
            let ev = ev.a1 as u64;
            let mut made = 0i32;
            loop {
                let e = rt::sys::event_create();
                if e.status != 0 {
                    break;
                }
                made += 1;
                let d = rt::sys::handle_duplicate(ev, 1u32 << 31);
                if d.status != 0 {
                    break;
                }
            }
            let _ = made;
            // (the job's kernel bytes are used up: a handle table that grows on without being charged would show here, up to its 20,000 handles)
            while rt::sys::handle_duplicate(ev, 1u32 << 31).status == 0 {}
            loop {
                rt::sys::thread_yield();
            }
        }
        // T294: the kernel memory one kind of record costs. Make threads (104), VMOs (105) or mappings (106) until the job says no, then stay
        // alive for the parent to measure what the kernel holds (`debug_stat` 109) against what the job was charged (the JOB topic's kernel bytes).
        104 => {
            extern "C" fn sleeper(_a: u64, _tid: u64) -> ! {
                static W: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                loop {
                    rt::sys::futex_wait(W.as_ptr(), 0, u64::MAX);
                }
            }
            let me = rt::sys::process_self().a1 as u64;
            loop {
                let rec = rt::SpawnArgs {
                    entry: sleeper as *const () as usize as u64,
                    flags: rt::abi::spawn::DETACHED,
                    ..Default::default()
                };
                if rt::sys::thread_spawn(me, &rec).status != 0 {
                    break;
                }
            }
            loop {
                rt::sys::thread_yield();
            }
        }
        105 => {
            loop {
                if rt::sys::vmo_create(1).status != 0 {
                    break;
                }
            }
            loop {
                rt::sys::thread_yield();
            }
        }
        106 => {
            let me = rt::sys::process_self().a1 as u64;
            let v = rt::sys::vmo_create(1);
            if v.status != 0 {
                return -1;
            }
            let v = v.a1 as u64;
            // (above the stack arena, where a program's fixed addresses are its own: the heap's window starts at 4 GiB, LLIM1)
            let mut at = rt::abi::user::STACK_ARENA_END;
            loop {
                if rt::sys::process_map(me, v, at, 0, 4096, 3).status != 0 {
                    break;
                }
                // (two pages apart, so that none merges and they share their page tables: each mapping is a region record, charged to the job as kernel
                // bytes, which end the loop, not the page limit: T297 round 2)
                at += 8192;
            }
            loop {
                rt::sys::thread_yield();
            }
        }
        109 => {
            // new page tables for ever: one page mapped and touched in each gigabyte, a yield between (the faults of a live process
            // allocate its tables with no big lock: T294's audit is taken while this runs; in the 8 GiB above the stack arena, 32 MiB apart: each in a
            // level-0 table of its own, and the heap's window below is not touched, LLIM1)
            let me = rt::sys::process_self().a1 as u64;
            let v = rt::sys::vmo_create(1);
            if v.status != 0 {
                return -1;
            }
            let v = v.a1 as u64;
            let mut i = 0u64;
            while i < 240 {
                let at = rt::abi::user::STACK_ARENA_END + (i << 25);
                if rt::sys::process_map(me, v, at, 0, 4096, 3).status != 0 {
                    break;
                }
                // SAFETY: the page at `at` was just mapped read-write in this process.
                unsafe { core::ptr::write_volatile(at as *mut u64, i) };
                rt::sys::thread_yield();
                i += 1;
            }
            loop {
                rt::sys::thread_yield();
            }
        }
        // T308: hold memory of every kind a teardown credits, say so on the bootstrap channel, and wait to be killed: a big VMO mapped and
        // touched (its pages go back through the dying-VMO drain), a second one touched and unmapped so that only its handle holds it (released by
        // the cleanup of the closed handles, then drained), small VMOs, sleeping threads with their stacks, events, a channel with messages queued
        // in an endpoint of its own (ipc bytes), and enough duplicated handles to grow its handle table. 141 also makes a process it never starts:
        // closing the child's handle table kills it, a teardown that the cleanup of the child's handles asks for.
        140 | 141 => {
            extern "C" fn sleeper(_a: u64, _tid: u64) -> ! {
                static W: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                loop {
                    rt::sys::futex_wait(W.as_ptr(), 0, u64::MAX);
                }
            }
            let me = rt::sys::process_self().a1 as u64;
            let touch = |pages: u64, at: u64| -> Option<u64> {
                let v = rt::sys::vmo_create(pages);
                if v.status != 0 {
                    return None;
                }
                let v = v.a1 as u64;
                if rt::sys::process_map(me, v, at, 0, pages * 4096, 3).status != 0 {
                    return None;
                }
                for i in 0..pages {
                    // SAFETY: the page is inside the region just mapped read-write in this process.
                    unsafe { core::ptr::write_volatile((at + i * 4096) as *mut u8, 1) };
                }
                Some(v)
            };
            if touch(200, rt::abi::user::STACK_ARENA_END + 0x2_0000_0000).is_none() {
                return -1;
            }
            if touch(100, rt::abi::user::STACK_ARENA_END + 0x3_0000_0000).is_none()
                || rt::sys::process_unmap(me, rt::abi::user::STACK_ARENA_END + 0x3_0000_0000).status
                    != 0
            {
                return -2;
            }
            for _ in 0..4 {
                if rt::sys::vmo_create(1).status != 0 {
                    return -3;
                }
            }
            for _ in 0..3 {
                let rec = rt::SpawnArgs {
                    entry: sleeper as *const () as usize as u64,
                    flags: rt::abi::spawn::DETACHED,
                    ..Default::default()
                };
                if rt::sys::thread_spawn(me, &rec).status != 0 {
                    return -4;
                }
            }
            let ev = rt::sys::event_create();
            if ev.status != 0 {
                return -5;
            }
            for _ in 0..300 {
                if rt::sys::handle_duplicate(ev.a1 as u64, 1u32 << 31).status != 0 {
                    return -6;
                }
            }
            let ch = rt::sys::channel_create();
            if ch.status != 0 {
                return -7;
            }
            let msg = [7u8; 100];
            for _ in 0..3 {
                if rt::sys::channel_write(ch.a1 as u64, msg.as_ptr(), 100, core::ptr::null(), 0)
                    .status
                    != 0
                {
                    return -8;
                }
            }
            if rt::start_arg() == 141 && rt::sys::process_create().status != 0 {
                return -9;
            }
            rt::sys::channel_write(rt::BOOTSTRAP, b"r".as_ptr(), 1, core::ptr::null(), 0);
            loop {
                static W: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                rt::sys::futex_wait(W.as_ptr(), 0, u64::MAX);
            }
        }
        112 => {
            // T305 B: a family worker (the suite's `unrelated_families_do_not_contend`). It is sent a VMO of 8 pages on the bootstrap
            // channel, maps it, and until it is killed faults in fresh pages of it by touching each, writes a page into it and reads it
            // back from a buffer on its own stack, and decommits it; every 16 rounds it reports the rounds made (a full channel drops the
            // report). Exits 1 without its VMO, 2 when the map is refused, and as below when a call is.
            const PAGES: u64 = 8;
            if rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX).status != 0
            {
                return 1;
            }
            let (mut b, mut got) = ([0u8; 4], [0u64; 1]);
            let r = rt::sys::channel_read(rt::BOOTSTRAP, b.as_mut_ptr(), 4, got.as_mut_ptr(), 1);
            if r.status != 0 || r.a2 != 1 {
                return 1;
            }
            let v = got[0];
            let me = rt::sys::process_self().a1 as u64;
            let m = rt::sys::process_map_anywhere(me, v, 0, PAGES * 4096, 3);
            if m.status != 0 {
                return 2;
            }
            let base = m.a1 as u64;
            let mut buf = [0x5au8; 4096];
            let mut n: u64 = 0;
            loop {
                for p in 0..PAGES {
                    // SAFETY: the page is inside the read-write mapping of the VMO just made, which this process never unmaps.
                    unsafe { core::ptr::write_volatile((base + p * 4096) as *mut u8, 1) };
                }
                // (the exit code names the call refused: 10 + its status's magnitude for the write, 40 + for the read, 70 + for the decommit)
                let w = rt::sys::vmo_write(v, 0, buf.as_ptr(), buf.len()).status;
                if w != 0 {
                    return 10 + w.unsigned_abs() as i32;
                }
                let rd = rt::sys::vmo_read(v, 0, buf.as_mut_ptr(), buf.len()).status;
                if rd != 0 {
                    return 40 + rd.unsigned_abs() as i32;
                }
                // (another worker's decommit of the same VMO may be under way: the call waits for it inside the kernel)
                let d = rt::sys::vmo_decommit(v, 0, PAGES * 4096).status;
                if d != 0 {
                    return 70 + d.unsigned_abs() as i32;
                }
                n = n.wrapping_add(1);
                if n.is_multiple_of(16) {
                    rt::sys::channel_write(
                        rt::BOOTSTRAP,
                        n.to_le_bytes().as_ptr(),
                        8,
                        core::ptr::null(),
                        0,
                    );
                }
            }
        }
        108 => {
            // nothing: the baseline a launched child costs
            loop {
                rt::sys::thread_yield();
            }
        }
        107 => {
            // processes (created, never started) until the job says no
            loop {
                if rt::sys::process_create().status != 0 {
                    break;
                }
            }
            loop {
                rt::sys::thread_yield();
            }
        }
        30 => {
            // S4.5: a memory hog. Commit and write one page after another (new RESERVE VMOs as needed: an ordinary one is charged its whole
            // size when it is made, T297) until the job's page limit says no; the exit code is how many pages it got.
            let mut pages = 0i32;
            loop {
                let v = rt::sys::vmo_create_flags(256, 0, rt::abi::vmo_flags::RESERVE);
                if v.status != 0 {
                    return if v.status == -15 { pages } else { -1 };
                }
                let vmo = v.a1 as u64;
                let buf = [1u8; 4096];
                for page in 0..256u64 {
                    let c = rt::sys::vmo_commit(vmo, page * 4096, 4096).status;
                    if c != 0 {
                        return if c == -15 { pages } else { -2 };
                    }
                    let w = rt::sys::vmo_write(vmo, page * 4096, buf.as_ptr(), 4096);
                    if w.status != 0 {
                        return if w.status == -15 { pages } else { -3 };
                    }
                    pages += 1;
                }
            }
        }
        31 => {
            // S4.5: no ambient authority over jobs. Bit 0: this program holds no root handle (AC1: it was started with no startup message,
            // and there is no call that makes one); bit 1: a job
            // handle made up from nothing is refused; bit 2: a process cannot be made when the
            // job allows none beyond this one (the parent sets processes = 1).
            let mut code = 0;
            if rt::roots::job().status == rt::abi::status::Status::BadHandle as i32 {
                code |= 1;
            }
            if rt::sys::job_create(
                77,
                &[
                    u64::MAX,
                    u64::MAX,
                    u64::MAX,
                    u64::MAX,
                    u64::MAX,
                    u64::MAX,
                    0,
                    u64::MAX,
                ],
            )
            .status
                == -1
            {
                code |= 2;
            }
            if rt::sys::process_create().status == -15 {
                code |= 4;
            }
            return code;
        }
        50 => {
            // S6a: no ambient device authority. Bit 0: this program holds no root resource (AC1); bit 1: made-up
            // handles mint nothing; bit 2: neither does an event (a wrong object).
            let mut code = 0;
            if rt::roots::resource().status == rt::abi::status::Status::BadHandle as i32 {
                code |= 1;
            }
            // (the RTC's page is a device window; `vmo_create_dma_in` is the DMA call since IOMMU12)
            if rt::sys::vmo_create_physical(77, 0x10_1000, 4096).status == -1
                && rt::sys::vmo_create_dma_in(77, 1, 0).status == -1
            {
                code |= 2;
            }
            let ev = rt::sys::event_create().a1 as u64;
            if rt::sys::vmo_create_physical(ev, 0x10_1000, 4096).status == -2
                && rt::sys::vmo_create_dma_in(ev, 1, 0).status == -2
            {
                code |= 4;
            }
            // IOMMU8: nor the PCI host's configuration space, a BAR in its memory window, or a function's domain
            if [(77, -1), (ev, -2)].iter().all(|&(h, e)| {
                rt::sys::vmo_create_physical(h, 0x3000_0000, 4096).status == e
                    && rt::sys::vmo_create_physical(h, 0x4000_0000, 4096).status == e
                    && rt::sys::iodomain_create(h, 0x28, 0).status == e
            }) {
                code |= 8;
            }
            return code;
        }
        32 => {
            // S4.5: a process bomb. Create processes until the job says no; the exit code is how
            // many it made (their handles are kept: they never start, so they cost only slots).
            let mut made = 0;
            loop {
                let r = rt::sys::process_create();
                if r.status != 0 {
                    return if r.status == -15 { made } else { -1 };
                }
                made += 1;
            }
        }
        33 => {
            // S4.5: a thread bomb. Threads on two static stacks: the second must be refused when
            // the job allows only this thread plus one more.
            let me = rt::sys::process_self().a1 as u64;
            let top1 = core::ptr::addr_of_mut!(STACK) as u64 + 8192;
            let first =
                rt::sys::thread_on_stack(me, spin_forever as *const () as usize as u64, top1, 0);
            let second =
                rt::sys::thread_on_stack(me, spin_forever as *const () as usize as u64, top1, 0);
            let mut code = 0;
            if first.status == 0 {
                code |= 1;
            }
            if second.status == -15 {
                code |= 2;
            }
            return code;
        }
        178 => {
            // HR2: this thread's handle goes to the parent, with 2,000 events left in the table: the process's teardown closes its channel to the parent
            // in its first slice and has many to go before this thread is TERMINATED.
            for _ in 0..2_000 {
                if rt::sys::event_create().status != 0 {
                    return 1;
                }
            }
            let me = rt::sys::thread_self();
            if me.status != 0 {
                return 2;
            }
            let h = [me.a1 as u64];
            let w = rt::sys::channel_write(rt::BOOTSTRAP, b"r".as_ptr(), 1, h.as_ptr(), 1);
            return i32::from(w.status != 0) * 3;
        }
        177 => {
            // HR2: at a job that allows one thread beside this one, a thread is made, waited for and made again. The wait ends only when the thread's
            // charge is back, so none is refused. 0, or the round that was (plus 1).
            let me = rt::sys::process_self().a1 as u64;
            let top = core::ptr::addr_of_mut!(STACK) as u64 + 8192;
            for round in 0..2_000 {
                let t =
                    rt::sys::thread_on_stack(me, exit_at_once as *const () as usize as u64, top, 0);
                if t.status != 0 {
                    return round + 1;
                }
                let w = rt::sys::object_wait(
                    t.a1 as u64,
                    rt::abi::signals::TERMINATED,
                    rt::sys::clock_get() + 20_000,
                );
                rt::sys::handle_close(t.a1 as u64);
                if w.status != 0 {
                    return -1;
                }
            }
            return 0;
        }
        34 => {
            // S4.5c: an IPC hog. Make socket pairs and fill them with data until the job's budget
            // says no; the exit code is how many KiB it managed to queue.
            let mut queued = 0usize;
            let block = [3u8; 1024];
            loop {
                let pair = rt::sys::socket_create();
                if pair.status != 0 {
                    return if pair.status == -15 {
                        (queued / 1024) as i32
                    } else {
                        -1
                    };
                }
                for _ in 0..32 {
                    let w = rt::sys::socket_write(pair.a1 as u64, block.as_ptr(), block.len());
                    if w.status != 0 {
                        // (NR14: the pair holds unread bytes, so the refusal for the quota is SHOULD_WAIT: a read would make room)
                        return if w.status == -15 || w.status == -6 {
                            (queued / 1024) as i32
                        } else {
                            -2
                        };
                    }
                    queued += w.a1;
                }
            }
        }
        35 => {
            // S4.5c: an object bomb. Make events until the job's object quota says no; the exit
            // code is how many it made.
            let mut made = 0;
            loop {
                let e = rt::sys::event_create();
                if e.status != 0 {
                    return if e.status == -15 { made } else { -1 };
                }
                made += 1;
            }
        }
        // S9 step 1 (the stream data-path prototype, S9-SPEC 4.7): a socket hand. It obeys commands on the bootstrap channel and
        // keeps one socket end: 'C' create a pair, keep one end and send the other back (the reply carries the handle);
        // 'H' take the end that comes with the message; 'W' n: write 4*n KiB into the kept end (reply: bytes written, the last
        // status, the end's signals); 'R' drain the kept end (reply: bytes read); 'X' exit.
        70 => return socket_hand(),
        174 => return accepter(),
        40 => return unmap_while_siblings_touch(),
        102 => return decommit_while_siblings_touch(),
        103 => return protect_while_siblings_write(),
        // T306: REPLACE swaps a mapping two sibling threads read; they see the old contents or the new, never a hole or a freed frame
        142 => return replace_while_siblings_read(),
        // OD158 (1): a space's shootdown reaches the harts the space ran on, and only those (`debug_stat` 271 to 274)
        145 => return ran_on_fences_only_the_harts_the_space_ran_on(),
        // T16: a client that maps a file's VMO (memfsd's `GetVmo`) and loads and stores through the mapping on command
        146 => return file_mapper(),
        // OF4: a second process that maps a VMO its parent hands it and runs shared futex calls on command
        149 => return futex_peer(),
        // KSC3: a thread of a child that sleeps on a private futex until it is killed (the suite's `futex_sleepers_elsewhere` row: the sleepers of the victim and of the other processes, each on a word of its own)
        152 => {
            // (a word of its own on its own stack: the helper's sleepers are spread over the buckets, as a process's many threads' are)
            let w = core::sync::atomic::AtomicU32::new(0);
            loop {
                rt::sys::futex_wait(w.as_ptr(), 0, u64::MAX);
            }
        }
        // OF4: a clone of a parent's region (`process_clone_region` SHARE, a forked child's MAP_SHARED mapping) sleeps on a shared futex in it
        150 => return cloned_futex_waiter(),
        // OSP4 part 3: a `channel_call` server (the suite's `pairs_on_different_harts_share_no_lock`): echo every request on the bootstrap channel until
        // the parent's end closes
        153 => return call_server(),
        // OSP4 part 3: a `channel_call` client of that test: the first message on the bootstrap channel carries the server's channel; call it until a
        // second message (the stop) arrives, then report the calls made
        154 => return call_client(),
        // TTB3: on a byte from the parent, 1,000 rounds of a full-path call (an event's handle duplicated and closed), then `d` on the bootstrap channel
        155 => return full_path_rounds(),
        // IPF1: a server that writes `r` and waits in `channel_reply_wait` until it is killed (the suite's `reply_and_wait_of_a_killed_server_stops_waiting`)
        169 => return reply_and_wait_for_ever(),
        170 => return map_all_and_wait_for_ever(),
        // KLIM4: the main stack grows down on touch: 1,700 frames of about 4 KiB (7 MiB, the stack is committed 64 pages at the top) each hold a pattern that is
        // checked on the way back; 0 when every one held, the depth of the first that did not otherwise
        171 => return stack_depth_check(),
        // KLIM4 follow-up: threads with a stack of more than one slice of page tables (130 MiB: `ksys::TABLE_CHUNK_PAGES` is 128 MiB), made and ended three times:
        // the tables are built and freed in slices; 0 when each ran and ended, 900 + the step otherwise
        172 => return big_stack_threads(),
        // NR5: a stranger that unmaps a range of its parent's space on command (the parent's process handle comes with a 16-byte record, address and length): it says
        // `r` when it has the handle, then, on a byte from the parent, makes the call once and says its status on the channel
        173 => return space_unmapper(),
        // OD238: a child started with no bootstrap channel by a parent that cloned its handles into it: the parent's handle value for an event is in the
        // first word of the page at `STACK_ARENA_END`; signal it with a user bit (the parent sees its own handle's object signalled) and end
        147 => return cloned_signaller(),
        // T324: the fake swap backend of the suite's swap tests
        148 => return swap_backend(),
        n if n & 0xff == 42 => return churn((n >> 8) as u64),
        // slice A (OD76): floating-point state. 60: keep a private FP pattern across preemption and
        // yields (mode in bits 8-15, seed above); 61: read every FP register at first use (all zero
        // expected, whatever other processes left in the unit); 62: three threads in one process, each
        // with its own pattern.
        n if n & 0xff == 60 => return fp_keep((n >> 16) as u64, ((n >> 8) & 0xff) as u64),
        61 => return fp_fresh(),
        // PL2: the vector twins. 92: keep a private vector state across preemption and yields (mode in bits 8-15, seed above); 93: read every
        // vector register at first use (all zero); 94: three threads, each with its own pattern; 95: use the vector unit, then run an
        // instruction user mode may not: the process dies
        n if n & 0xff == 92 => return vec_keep((n >> 16) as u64, ((n >> 8) & 0xff) as u64, 0),
        93 => return vec_fresh(),
        96 => return vec_edges(),
        // PL3: the user build is RVA23U64: a vector loop and `cbo.zero` over a page with no `.option` (the target features enable them)
        98 => return rva23_loop_and_cbo(),
        97 => return vec_load_first(),
        94 => return vec_threads(),
        95 => {
            let _ = vlenb();
            // SAFETY: as variant 5: traps and ends the process.
            unsafe { asm!("csrr t0, sstatus") };
        }
        62 => return fp_threads(),
        // 63: use FP, then run an instruction user mode may not: the process dies (the unit being
        // enabled must not turn a genuine illegal instruction into anything else)
        63 => {
            let mut got = [0u64; 32];
            fp_store(&mut got);
            // SAFETY: as variant 5: traps and ends the process.
            unsafe { asm!("csrr t0, sstatus") };
        }
        // 64: take our own process handle (every runtime program does, on its first heap growth), then
        // spin: the parent closing its handle must still kill us (review 2026-11-14: it did not)
        64 => {
            let _ = rt::sys::process_self();
            loop {
                core::hint::spin_loop();
            }
        }
        n if n & 0xff == 51 => {
            // S7b: a wake from another process on the same address number wakes nobody: the exit
            // code is 100 plus the number of threads it woke (0 expected), 1 if the call failed.
            let r = rt::sys::futex_wake((n >> 8) as *const u32, 10);
            return if r.status == 0 { 100 + r.a1 as i32 } else { 1 };
        }
        // 66: a confined program tries to raise its priority (slice SC): above its job's maximum is refused with
        // ACCESS_DENIED, within it works and reads back. Exit code 0 if all of that holds; else a code that says which.
        66 => {
            use rt::abi::status::Status as S;
            let denied = rt::sys::thread_set_sched(0, 63, 0).status;
            if denied != S::AccessDenied.code() {
                return 1;
            }
            if rt::sys::thread_set_sched(0, 12, 0).status != 0 {
                return 2;
            }
            let got = rt::sys::thread_sched(0);
            if got.status != 0 || got.a1 & 0xff != 12 || (got.a1 >> 16) & 0xff != 12 {
                return 3;
            }
            return 0;
        }
        // 67: raise the own priority to the job's limit, say so, wait to be told, report the priority then (the
        // parent lowers the job's maximum in between: PR1, every thread of the job is clamped at once).
        67 => {
            if rt::sys::thread_set_sched(0, 15, 0).status != 0 {
                return 1;
            }
            rt::sys::channel_write(rt::BOOTSTRAP, b"r".as_ptr(), 1, core::ptr::null(), 0);
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX);
            let mut b = [0u8; 1];
            rt::sys::channel_read(rt::BOOTSTRAP, b.as_mut_ptr(), 1, core::ptr::null_mut(), 0);
            return (rt::sys::thread_sched(0).a1 & 0xff) as i32;
        }
        // 68: spawn three threads that sleep for ever, then (mode in the high bits) exit, fault or wait to be killed:
        // everything the process held, spawned stacks included, must come back (review 2026-11-15, finding 1).
        n if n & 0xff == 68 => {
            extern "C" fn sleeper(_a: u64, _tid: u64) -> ! {
                static W: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                loop {
                    rt::sys::futex_wait(W.as_ptr(), 0, u64::MAX);
                }
            }
            let me = rt::sys::process_self().a1 as u64;
            for _ in 0..3 {
                let rec = rt::SpawnArgs {
                    entry: sleeper as *const () as usize as u64,
                    flags: rt::abi::spawn::DETACHED,
                    ..Default::default()
                };
                if rt::sys::thread_spawn(me, &rec).status != 0 {
                    return 1;
                }
            }
            match n >> 8 {
                0 => return 0,
                1 => {
                    // SAFETY: a deliberate fault.
                    unsafe { core::ptr::write_volatile(8 as *mut u32, 1) };
                    return 2;
                }
                _ => {
                    rt::sys::channel_write(rt::BOOTSTRAP, b"r".as_ptr(), 1, core::ptr::null(), 0);
                    loop {
                        core::hint::spin_loop();
                    }
                }
            }
        }
        71 => {
            // SIG2: count in a loop and report the count on the bootstrap channel now and then (a full channel drops the
            // report): a parent sees whether the process runs by whether reports arrive.
            let mut n: u64 = 0;
            loop {
                n = n.wrapping_add(1);
                if n & 0x1fff == 0 {
                    rt::sys::channel_write(
                        rt::BOOTSTRAP,
                        n.to_le_bytes().as_ptr(),
                        8,
                        core::ptr::null(),
                        0,
                    );
                }
                core::hint::spin_loop();
            }
        }
        156 => {
            // OLF2: a breakpoint, for a parent's exception channel
            // SAFETY: `ebreak` traps to the kernel and touches no memory.
            unsafe { asm!("ebreak") };
        }
        157 => {
            // OLF2: a load from a page nothing maps yet: the parent's exception handler maps a zero page there and retries
            // SAFETY: the load faults until the parent has mapped the page, and then reads it.
            return unsafe { core::ptr::read_volatile(0x700_0000 as *const u32) } as i32;
        }
        72 => {
            // SIG2: stop the whole process (this thread included), and say so once resumed, then exit 4
            // (its own `process_self` handle has no KILL, so the parent sends it a handle to the process that has)
            rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX);
            let (mut buf, mut got) = ([0u8; 4], [0u64; 1]);
            let r = rt::sys::channel_read(rt::BOOTSTRAP, buf.as_mut_ptr(), 4, got.as_mut_ptr(), 1);
            if r.status != 0 || r.a2 != 1 || rt::sys::process_suspend(got[0]).status != 0 {
                return 1;
            }
            rt::sys::channel_write(rt::BOOTSTRAP, b"r".as_ptr(), 1, core::ptr::null(), 0);
            return 4;
        }
        52 => {
            // S7b: sleep on a futex forever (until killed): nothing may be left behind
            static WORD: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
            // tell the parent we are about to sleep (it then waits a moment and kills us)
            rt::sys::channel_write(rt::BOOTSTRAP, b"s".as_ptr(), 1, core::ptr::null(), 0);
            rt::sys::futex_wait(WORD.as_ptr(), 0, u64::MAX);
            return 3; // not reached unless woken, which nobody does
        }
        41 => {
            // S5d: a process with two spinning sibling threads (and itself spinning): ended from
            // outside while they run on other harts.
            let me = rt::sys::process_self().a1 as u64;
            // (indexed on purpose: an iterator would make a reference to the `static mut`, and only its address may be taken)
            #[allow(clippy::needless_range_loop)]
            for k in 0..2 {
                // SAFETY: only the address of the static stack is taken; each new thread owns its own.
                let top = unsafe { core::ptr::addr_of_mut!(WORKER_STACKS.0[k]) } as u64 + 8192;
                rt::sys::thread_on_stack(me, spin_forever as *const () as usize as u64, top, 0);
            }
            loop {
                core::hint::spin_loop();
            }
        }
        n if n & 0xff == 13 => {
            // The same isolation check, switching processes through the `thread_yield`
            // syscall (the other way a process loses the CPU, so the other return path).
            let marker = (n >> 8) as u64;
            let mut cell = marker;
            let until = rt::sys::clock_get() + 25;
            while rt::sys::clock_get() < until {
                rt::sys::thread_yield();
                if core::hint::black_box(unsafe { core::ptr::read_volatile(&cell) }) != marker {
                    return 1;
                }
                // SAFETY: a plain volatile store to a local.
                unsafe { core::ptr::write_volatile(&mut cell, marker) };
            }
            return marker as i32;
        }
        n if n & 0xff == 9 => {
            // Memory isolation: every process has its own stack at the same address. Keep a
            // private marker there across timer preemption (other processes run meanwhile
            // under their own address spaces) and verify it never changes.
            let marker = (n >> 8) as u64;
            let mut cell = marker;
            let until = rt::sys::clock_get() + 25;
            let mut i = 0u64;
            // Mostly pure user-mode spinning (a syscall only every 4096 iterations), so the
            // timer interrupts land on user instructions and the process is resumed in the
            // middle of its own code, not at a syscall return.
            loop {
                i += 1;
                if core::hint::black_box(unsafe { core::ptr::read_volatile(&cell) }) != marker {
                    return 1; // someone else's memory (or a wrong address space) showed through
                }
                // SAFETY: a plain volatile store to a local.
                unsafe { core::ptr::write_volatile(&mut cell, marker) };
                if i.is_multiple_of(4096) && rt::sys::clock_get() >= until {
                    break;
                }
            }
            return marker as i32;
        }
        // DL5: threads at the program's entry on one caller's stack, one after the other, then a module's TLS added: each block left the list with its
        // thread, or the second would be linked to itself and the walk would not end
        175 => return entry_threads_on_one_stack(),
        176 => rt::sys::thread_exit(0),
        _ => {}
    }
    0
}

/// DL5: mode 175 (0: as expected).
fn entry_threads_on_one_stack() -> i32 {
    extern "C" {
        fn _start();
    }
    const BYTES: u64 = 8 * 4096;
    let me = rt::sys::process_self();
    let v = rt::sys::vmo_create(BYTES / 4096);
    if me.status != 0 || v.status != 0 {
        return 1;
    }
    let (me, v) = (me.a1 as u64, v.a1 as u64);
    let m = rt::sys::process_map_anywhere(me, v, 0, BYTES, 3);
    if m.status != 0 {
        return 2;
    }
    for _ in 0..2 {
        let entry = _start as *const () as u64;
        let t = rt::sys::thread_on_stack(me, entry, m.a1 as u64 + BYTES, 176);
        if t.status != 0 {
            return 3;
        }
        let until = rt::sys::clock_get() + 30_000;
        let w = rt::sys::object_wait(t.a1 as u64, rt::abi::signals::TERMINATED, until);
        rt::sys::handle_close(t.a1 as u64);
        if w.status != 0 {
            return 4;
        }
    }
    static IMAGE: [u8; 8] = [1; 8];
    match rt::tls::add_module(&IMAGE, 64, 16, 0) {
        Ok(_) => 0,
        Err(_) => 5,
    }
}

/// IOMMU12, the hostile-driver matrix: a driver process that holds exactly the handles it is sent (a device claim's, in the driver's
/// job) and makes the calls the suite asks for with them, nothing of its own. The first message carries the handles; the reply is
/// their numbers here (8 bytes each). Then each request is eight words: an operation (0 a system call by number, 1 and 2 are gone with the
/// two old DMA calls (AC1), 3 map one of its handles into itself anywhere (handle, offset,
/// bytes, permissions; `a1` the address), 4 a store to its own memory or device mapping (address, width 1, 2, 4 or 8, value), 5 a load
/// (address, width; `a1` the value), 6 rounds of a map and an unmap (domain, DMA VMO, pages, rounds; `a1` the rounds that succeeded), anything else exit), the number and six arguments; the reply is three words, the status
/// (sign-extended), `a1` and `a2`. A closed channel ends it too. With 3 to 5 it drives its device itself: it writes the descriptors
/// in its rings and rings the doorbell in its own mapping of the register BAR it was given.
fn hostile_driver() -> i32 {
    let rd = |m: &mut [u8], h: &mut [u64]| {
        if rt::sys::object_wait(
            rt::BOOTSTRAP,
            rt::abi::signals::READABLE | rt::abi::signals::PEER_CLOSED,
            u64::MAX,
        )
        .status
            != 0
        {
            return None;
        }
        let r = rt::sys::channel_read(
            rt::BOOTSTRAP,
            m.as_mut_ptr(),
            m.len(),
            h.as_mut_ptr(),
            h.len(),
        );
        (r.status == 0).then_some((r.a1, r.a2))
    };
    let mut m = [0u8; 64];
    let mut hs = [0u64; 16];
    let Some((_, n)) = rd(&mut m, &mut hs) else {
        return 100;
    };
    let mut out = [0u8; 128];
    for (i, h) in hs[..n].iter().enumerate() {
        out[8 * i..8 * i + 8].copy_from_slice(&h.to_le_bytes());
    }
    rt::sys::channel_write(rt::BOOTSTRAP, out.as_ptr(), 8 * n, core::ptr::null(), 0);
    loop {
        let Some((len, _)) = rd(&mut m, &mut []) else {
            return 0;
        };
        if len != 64 {
            return 101;
        }
        let w = |i: usize| u64::from_le_bytes(m[8 * i..8 * i + 8].try_into().unwrap_or([0; 8]));
        let args = [w(2), w(3), w(4), w(5), w(6), w(7)].map(|a| a as usize);
        let r = match w(0) {
            0 => rt::syscall(w(1) as usize, args),
            3 => {
                let me = rt::sys::process_self();
                if me.status != 0 {
                    me
                } else {
                    let r = rt::sys::process_map(
                        me.a1 as u64,
                        w(2),
                        0,
                        w(3),
                        w(4),
                        w(5) | rt::abi::map_flags::ANYWHERE,
                    );
                    rt::sys::handle_close(me.a1 as u64);
                    r
                }
            }
            4 => {
                let a = w(2) as usize;
                // SAFETY: none in the usual sense: this process is a deliberately hostile driver that stores wherever the suite tells it
                // to (its own mappings, by the protocol); a wrong address faults the process, which the suite sees as a dead driver.
                unsafe {
                    match w(3) {
                        1 => core::ptr::write_volatile(a as *mut u8, w(4) as u8),
                        2 => core::ptr::write_volatile(a as *mut u16, w(4) as u16),
                        4 => core::ptr::write_volatile(a as *mut u32, w(4) as u32),
                        _ => core::ptr::write_volatile(a as *mut u64, w(4)),
                    }
                }
                rt::Ret {
                    status: 0,
                    a1: 0,
                    a2: 0,
                    a3: 0,
                }
            }
            5 => {
                let a = w(2) as usize;
                // SAFETY: as for 4, a load.
                let v = unsafe {
                    match w(3) {
                        1 => u64::from(core::ptr::read_volatile(a as *const u8)),
                        2 => u64::from(core::ptr::read_volatile(a as *const u16)),
                        4 => u64::from(core::ptr::read_volatile(a as *const u32)),
                        _ => core::ptr::read_volatile(a as *const u64),
                    }
                };
                rt::Ret {
                    status: 0,
                    a1: v as usize,
                    a2: 0,
                    a3: 0,
                }
            }
            6 => {
                // (ODV4: rounds of `iodomain_map` of `pages` pages of a DMA VMO and its `iodomain_unmap`, on its own domain, while the suite does the same on
                // another hart: the count that succeeded, and the status of the first that did not)
                let (dom, vmo, pages, rounds) = (w(2), w(3), w(4), w(5));
                let mut ok = 0usize;
                let mut status = 0;
                for _ in 0..rounds {
                    let m = rt::sys::iodomain_map(dom, vmo, 0, pages, 3);
                    if m.status != 0 {
                        status = m.status;
                        break;
                    }
                    let u = rt::sys::iodomain_unmap(dom, m.a1 as u64, pages);
                    if u.status != 0 {
                        status = u.status;
                        break;
                    }
                    ok += 1;
                }
                rt::Ret {
                    status,
                    a1: ok,
                    a2: 0,
                    a3: 0,
                }
            }
            _ => return 0,
        };
        let mut rep = [0u8; 24];
        rep[..8].copy_from_slice(&(i64::from(r.status) as u64).to_le_bytes());
        rep[8..16].copy_from_slice(&(r.a1 as u64).to_le_bytes());
        rep[16..].copy_from_slice(&(r.a2 as u64).to_le_bytes());
        rt::sys::channel_write(rt::BOOTSTRAP, rep.as_ptr(), 24, core::ptr::null(), 0);
    }
}

#[repr(align(16))]
struct WorkerStacks([[u8; 8192]; 2]);
static mut WORKER_STACKS: WorkerStacks = WorkerStacks([[0; 8192]; 2]);

#[repr(align(16))]
#[allow(dead_code)]
struct Stack([u8; 8192]);
static mut STACK: Stack = Stack([0; 8192]);

static mut WD_BUF: [u8; 69632] = [0x5a; 69632];

/// Start a second thread running `f(arg)` on a static stack; returns its thread handle.
fn spawn(f: extern "C" fn(usize) -> !, arg: usize) -> u64 {
    let me = rt::sys::process_self().a1 as u64;
    // Only the address of the static is taken; the one new thread uses it as its stack.
    let top = core::ptr::addr_of_mut!(STACK) as u64 + 8192;
    let r = rt::sys::thread_on_stack(me, f as *const () as usize as u64, top, arg as u64);
    if r.status != 0 {
        rt::sys::exit(100 + (-(r.status as i64)) as i32);
    }
    r.a1 as u64
}

extern "C" fn exit_at_once(_: usize) -> ! {
    rt::sys::thread_exit(0)
}

extern "C" fn spin_forever(_: usize) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

extern "C" fn exit_soon(_: usize) -> ! {
    let t = rt::sys::clock_get() + 3;
    // an event nobody signals: a timed wait
    let ev = rt::sys::event_create().a1 as u64;
    rt::sys::object_wait(ev, 1 << 24, t);
    rt::sys::exit(9)
}

extern "C" fn fault(_: usize) -> ! {
    // SAFETY: deliberately invalid; the kernel must end the whole process.
    unsafe { core::ptr::read_volatile(core::ptr::null::<u64>()) };
    loop {
        core::hint::spin_loop();
    }
}

extern "C" fn thread_exit_four(_: usize) -> ! {
    rt::sys::thread_exit(4)
}

extern "C" fn exit_eight(_: usize) -> ! {
    rt::sys::thread_exit(8)
}

extern "C" fn exit_eight_late(_: usize) -> ! {
    let gate = rt::sys::event_create().a1 as u64;
    rt::sys::object_wait(gate, 1 << 24, rt::sys::clock_get() + 20);
    rt::sys::thread_exit(8)
}

// ---- S5d: remote TLB shootdown ----

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Where the changing mapping lives: above the stack arena, where nothing the kernel places lands (in the stack arena a thread stack may be, T272).
const X: u64 = rt::abi::user::STACK_ARENA_END;
const ROUNDS: u64 = 300;
const READ: u64 = 1;
const IDLE: u64 = 2;

/// (round << 2) | state: what the workers should be doing.
static PHASE: AtomicU64 = AtomicU64::new(0);
static READ_ACKS: AtomicU64 = AtomicU64::new(0);
static IDLE_ACKS: AtomicU64 = AtomicU64::new(0);
/// The first round in which a worker read a value that was not the current mapping's.
static FAIL: AtomicU64 = AtomicU64::new(0);

fn pattern(round: u64) -> u64 {
    0x5eed_0000_0000_0000 | (round * 0x0101_0101)
}

/// How many turns a waiting thread of these tests spins before it yields its hart.
const SPINS_PER_YIELD: u64 = 4096;

/// One turn of a wait in the sibling tests (`spins` counts the turns so far): mostly a spin, so that a thread on a hart of its own keeps
/// running there with its translations cached (the point of the tests), and every [`SPINS_PER_YIELD`] turns a yield. With fewer harts
/// than threads (one hart: the kernel-only boots and KT5's instruction counts) the thread being waited for gets the hart at once instead
/// of at the end of the waiter's time slice: a round there took a dozen time slices, and the 300 rounds of each test most of a minute.
///
/// The tests' power at several harts rests on this: a yield with nothing else queued on the hart (`yield_fast`) leaves the caller where it
/// is, with no `satp` write, no `sfence` and no migration, so its cached translations survive it. A change to what a yield does must rerun
/// the three negative controls of `os-boot-test-smp-neg` at four harts (`fault-skip-shootdown`, `fault-decommit-no-shootdown`,
/// `fault-protect-no-shootdown`): they are in the soak tier, so no gate would notice the tests going blind. (What does not depend on the
/// emulator is on the host: `ksys/tests/shootdown_model.rs` checks in the feature gate that every unmap, protect and decommit asks for the
/// remote flush, against harts that keep every translation until flushed, T193; these tests check that the machine then honours it.)
fn relax(spins: u64) {
    if spins.is_multiple_of(SPINS_PER_YIELD) {
        rt::sys::thread_yield();
    } else {
        core::hint::spin_loop();
    }
}

/// Two sibling threads read a page that the main thread unmaps and remaps, round after round,
/// with the harts they run on caching the translation in between. If an unmap did not reach the
/// other harts' TLBs, a worker would read the *previous* round's data through its stale entry
/// (a different frame from the new mapping). The exit code is 0, or the first failing round.
fn unmap_while_siblings_touch() -> i32 {
    let me = rt::sys::process_self().a1 as u64;
    // (indexed on purpose: an iterator would make a reference to the `static mut`, and only its address may be taken)
    #[allow(clippy::needless_range_loop)]
    for k in 0..2 {
        // SAFETY: only the address of the static stack is taken; each worker owns its own.
        let top = unsafe { core::ptr::addr_of_mut!(WORKER_STACKS.0[k]) } as u64 + 8192;
        let t = rt::sys::thread_on_stack(me, reader as *const () as usize as u64, top, k as u64);
        if t.status != 0 {
            return 900 + (-(t.status as i64)) as i32;
        }
    }
    // (the previous round's VMOs stay open until this round's is mapped: a stale translation of the old page then shows the old bytes, whatever order the
    // allocator hands frames back in; closing them first let a freed frame come straight back, and a missing shootdown went unseen: soak, 2026-11-23)
    let mut previous: [u64; 2] = [0, 0];
    for round in 1..=ROUNDS {
        let v = rt::sys::vmo_create(1);
        if v.status != 0 {
            return 910;
        }
        let vmo = v.a1 as u64;
        let want = pattern(round).to_le_bytes();
        if rt::sys::vmo_write(vmo, 0, want.as_ptr(), 8).status != 0 {
            return 911;
        }
        // map it read-only at X (PF_R = 1)
        if rt::sys::process_map(me, vmo, X, 0, 4096, 1).status != 0 {
            return 912;
        }
        for h in previous {
            if h != 0 {
                rt::sys::handle_close(h);
            }
        }
        // a second VMO with other contents, to give a freed frame something to be reused for
        let junk = rt::sys::vmo_create(1).a1 as u64;
        let _ = rt::sys::vmo_write(junk, 0, [0xee; 8].as_ptr(), 8);
        PHASE.store((round << 2) | READ, Ordering::Release);
        let mut spins = 0u64;
        while READ_ACKS.load(Ordering::Acquire) < 2 * round {
            spins += 1;
            if spins > 400_000_000 {
                return 920;
            }
            relax(spins);
        }
        PHASE.store((round << 2) | IDLE, Ordering::Release);
        spins = 0;
        while IDLE_ACKS.load(Ordering::Acquire) < 2 * round {
            spins += 1;
            if spins > 400_000_000 {
                return 921;
            }
            relax(spins);
        }
        // nobody is reading X now; take the mapping away and free the frame
        if rt::sys::process_unmap(me, X).status != 0 {
            return 913;
        }
        previous = [vmo, junk];
        if FAIL.load(Ordering::Acquire) != 0 {
            return FAIL.load(Ordering::Acquire) as i32;
        }
    }
    for h in previous {
        if h != 0 {
            rt::sys::handle_close(h);
        }
    }
    FAIL.load(Ordering::Acquire) as i32
}

extern "C" fn reader(_id: usize) -> ! {
    let mut read_round = 0u64;
    let mut idle_round = 0u64;
    let mut spins = 0u64;
    loop {
        let ph = PHASE.load(Ordering::Acquire);
        let (round, state) = (ph >> 2, ph & 3);
        if state == READ && round > read_round {
            let want = pattern(round);
            for _ in 0..40 {
                // SAFETY: X is mapped (read-only) by the main thread for this whole phase.
                let got = unsafe { core::ptr::read_volatile(X as *const u64) };
                if got != want {
                    let _ = FAIL.compare_exchange(0, round, Ordering::AcqRel, Ordering::Acquire);
                }
            }
            read_round = round;
            READ_ACKS.fetch_add(1, Ordering::AcqRel);
        } else if state == IDLE && round > idle_round {
            idle_round = round;
            IDLE_ACKS.fetch_add(1, Ordering::AcqRel);
        }
        spins = spins.wrapping_add(1);
        relax(spins);
    }
}

// ---- OD158 (1), TLB2: `ran_on` ----

static RO_GO: AtomicU64 = AtomicU64::new(0);
static RO_READ_ACKS: AtomicU64 = AtomicU64::new(0);
static RO_IDLE_ACKS: AtomicU64 = AtomicU64::new(0);
static RO_STOP: AtomicU64 = AtomicU64::new(0);

/// A sibling for `ran_on_fences_only_the_harts_the_space_ran_on`: while `RO_GO` is 1 it reads the page at X (its hart caches the translation) and says so
/// once; when `RO_GO` is 0 it reads nothing (the page is about to go) and says so once; it spins until `RO_STOP`.
extern "C" fn ro_reader(_id: usize) -> ! {
    let (mut read, mut idle) = (false, false);
    let mut spins = 0u64;
    while RO_STOP.load(Ordering::Acquire) == 0 {
        if RO_GO.load(Ordering::Acquire) == 1 {
            for _ in 0..40 {
                // SAFETY: X is mapped (read-only) by the main thread for as long as `RO_GO` is 1 (it clears it, and waits for both idle acks, before the unmap).
                let _ = unsafe { core::ptr::read_volatile(X as *const u64) };
            }
            if !read {
                read = true;
                RO_READ_ACKS.fetch_add(1, Ordering::AcqRel);
            }
        } else if read && !idle {
            idle = true;
            RO_IDLE_ACKS.fetch_add(1, Ordering::AcqRel);
        }
        spins = spins.wrapping_add(1);
        relax(spins);
    }
    rt::sys::thread_exit(0)
}

/// `ran_on` (OD158 (1), TLB2) as the machine shows it: the harts a shootdown of this space reaches are the harts that ran it, less the unmapper's own, and not
/// every hart. `debug_stat` 271 is the set of harts that ran the caller's space, 272 the harts fenced for it in all, 273 the harts the last shootdown reached
/// and 274 the online harts. Two parts: (1) a process whose only thread has been running (one hart, or a few if it moved), then (2) the same process with two
/// siblings reading the page on other harts. Sticky bits only grow and the unmapper is in the set, so the harts the unmap reached number between
/// `|ran before & online| - 1` and `|ran after & online| - 1`, and are all in the set after: a broadcast to every hart would exceed it on a four-hart
/// machine when the space ran on two. Exit code 0, or the number of the check that failed. QEMU drops its translations at every `satp` write, so this shows
/// the paths run and fence the right number of harts, not that they fence enough (the host models do that).
fn ran_on_fences_only_the_harts_the_space_ran_on() -> i32 {
    // AC1: the kernel sends this program a debug resource (the counters below are read with it)
    if let Ok(env) = rt::startup::read() {
        rt::roots::take_from(&env);
    }
    let me = rt::sys::process_self().a1 as u64;
    // (one unmap of a mapped, touched page; the sets and the count around it)
    let one_unmap = |tag: i32| -> Result<(u64, u64, u64, u64), i32> {
        let v = rt::sys::vmo_create(1);
        if v.status != 0 {
            return Err(tag + 1);
        }
        let vmo = v.a1 as u64;
        if rt::sys::process_map(me, vmo, X, 0, 4096, 1).status != 0 {
            return Err(tag + 2);
        }
        // SAFETY: X was just mapped read-only for one page, and nothing unmaps it until this function does.
        let _ = unsafe { core::ptr::read_volatile(X as *const u64) };
        let (ran_before, fenced_before) = (rt::sys::debug_stat(271), rt::sys::debug_stat(272));
        let st = rt::sys::process_unmap(me, X).status;
        let (ran_after, last, fenced_after, online) = (
            rt::sys::debug_stat(271),
            rt::sys::debug_stat(273),
            rt::sys::debug_stat(272),
            rt::sys::debug_stat(274),
        );
        rt::sys::handle_close(vmo);
        if st != 0 {
            return Err(tag + 3);
        }
        let reached = last.count_ones() as u64;
        let (lo, hi) = (
            u64::from((ran_before & online).count_ones()).saturating_sub(1),
            u64::from((ran_after & online).count_ones()).saturating_sub(1),
        );
        if ran_before == 0 || ran_after & ran_before != ran_before {
            return Err(tag + 4); // (the set is sticky: it never loses a hart here, and a space that has run has one)
        }
        if last & !ran_after != 0 {
            return Err(tag + 5); // (a hart outside the set was fenced)
        }
        if reached < lo || reached > hi {
            return Err(tag + 6); // (not the set less the unmapper's own)
        }
        if fenced_after < fenced_before + reached {
            return Err(tag + 7); // (the count of harts fenced did not grow by what the last shootdown reached)
        }
        Ok((ran_before, last, fenced_before, fenced_after))
    };
    // (1) the process as it is: its main thread only
    if let Err(code) = one_unmap(100) {
        return code;
    }
    // (2) two siblings that read the page, each on a hart of its own (one hart: only one sibling can, and nothing can be fenced)
    #[allow(clippy::needless_range_loop)]
    for k in 0..2 {
        // SAFETY: only the address of the static stack is taken; each worker owns its own.
        let top = unsafe { core::ptr::addr_of_mut!(WORKER_STACKS.0[k]) } as u64 + 8192;
        let t = rt::sys::thread_on_stack(me, ro_reader as *const () as usize as u64, top, k as u64);
        if t.status != 0 {
            return 900 + (-(t.status as i64)) as i32;
        }
    }
    let v = rt::sys::vmo_create(1);
    if v.status != 0 || rt::sys::process_map(me, v.a1 as u64, X, 0, 4096, 1).status != 0 {
        return 200;
    }
    RO_GO.store(1, Ordering::Release);
    if !spin_until(&RO_READ_ACKS, 2) {
        return 201;
    }
    // (the harts that can run the process at once: the siblings are in their loops, so the set must have grown to at least two harts when there are two to be had)
    let online = rt::sys::debug_stat(274);
    let want = online.count_ones().min(2);
    let mut spins = 0u64;
    while rt::sys::debug_stat(271).count_ones() < want {
        spins += 1;
        if spins > 2_000_000 {
            return 202;
        }
        relax(spins);
    }
    RO_GO.store(0, Ordering::Release);
    if !spin_until(&RO_IDLE_ACKS, 2) {
        return 203;
    }
    let (ran_before, fenced_before) = (rt::sys::debug_stat(271), rt::sys::debug_stat(272));
    if rt::sys::process_unmap(me, X).status != 0 {
        return 204;
    }
    let (last, fenced_after) = (rt::sys::debug_stat(273), rt::sys::debug_stat(272));
    if want >= 2 && (last == 0 || fenced_after <= fenced_before) {
        return 205; // (a space that ran on several harts fenced none of them)
    }
    let lo = u64::from((ran_before & online).count_ones()).saturating_sub(1);
    if u64::from(last.count_ones()) < lo {
        return 206;
    }
    if last & !rt::sys::debug_stat(271) != 0 {
        return 207;
    }
    RO_STOP.store(1, Ordering::Release);
    rt::sys::handle_close(v.a1 as u64);
    // (3) T312: the flush by range
    match flush_counts(300) {
        Ok(()) => 0,
        Err(code) => code,
    }
}

/// T312 (OD158 (1), SCHED-SMP-SPEC 3.10) as the machine shows it: an unmap of one page is one flush by range (`debug_stat` 275 counts the ranges, 276 the whole
/// ASIDs, 277 the whole TLBs, 278 the pages the ranges named in all, 279 the ASIDs the space may be cached under), so five of them are five ranged flushes and no
/// whole-TLB one; one of a hundred pages is two (the call clears 64 entries a step and flushes each before the frames of what went are given back). A resident
/// neighbour in the same table keeps the unmaps from freeing it, which would be a flush of the ASID whole. Returns the number of the check that failed. QEMU drops
/// its translations at every `satp` write, so this shows that the paths make the flushes they should and count them, not that a flush by range reaches
/// far enough (`kcore/tests/asid_model.rs`, `kcore/tests/unmapbatch.rs` and `ksys/tests/shootdown_model.rs` do that).
fn flush_counts(tag: i32) -> Result<(), i32> {
    let me = rt::sys::process_self().a1 as u64;
    let y = X + 0x4000_0000;
    let stat = || {
        (
            rt::sys::debug_stat(275),
            rt::sys::debug_stat(276),
            rt::sys::debug_stat(277),
            rt::sys::debug_stat(278),
        )
    };
    let map = |va: u64, pages: u64| -> Result<u64, i32> {
        let v = rt::sys::vmo_create(pages);
        if v.status != 0 {
            return Err(tag + 1);
        }
        if rt::sys::process_map(me, v.a1 as u64, va, 0, pages * 4096, 1).status != 0 {
            return Err(tag + 2);
        }
        Ok(v.a1 as u64)
    };
    let neighbour = map(y + 0x10_0000, 1)?;
    // SAFETY: the neighbour was just mapped read-only for one page; nothing unmaps it until the end of this function.
    let _ = unsafe { core::ptr::read_volatile((y + 0x10_0000) as *const u64) };
    let n = rt::sys::debug_stat(279);
    if n == 0 || n > 4 {
        return Err(tag + 3); // (the space is cached under at least one ASID, and under few)
    }
    let before = stat();
    for _ in 0..5 {
        let v = map(y, 1)?;
        // SAFETY: mapped read-only for one page just above.
        let _ = unsafe { core::ptr::read_volatile(y as *const u64) };
        if rt::sys::process_unmap(me, y).status != 0 {
            return Err(tag + 4);
        }
        rt::sys::handle_close(v);
    }
    let after = stat();
    if after.0 != before.0 + 5 * n {
        return Err(tag + 5); // (a ranged flush under each ASID the space holds, one unmap each)
    }
    if after.2 != before.2 {
        return Err(tag + 6); // (a whole-TLB flush)
    }
    if after.3 != before.3 + 5 * n {
        return Err(tag + 7); // (one page named by each)
    }
    // a hundred pages, every one touched
    let v = map(y, 100)?;
    for p in 0..100u64 {
        // SAFETY: the hundred pages were just mapped read-only.
        let _ = unsafe { core::ptr::read_volatile((y + p * 4096) as *const u64) };
    }
    let before = stat();
    if rt::sys::process_unmap(me, y).status != 0 {
        return Err(tag + 8);
    }
    let after = stat();
    rt::sys::handle_close(v);
    if after.0 != before.0 + 2 * n {
        return Err(tag + 9); // (a step of 64 and a step of 36)
    }
    if after.2 != before.2 {
        return Err(tag + 10);
    }
    if after.3 != before.3 + 100 * n {
        return Err(tag + 11);
    }
    if rt::sys::process_unmap(me, y + 0x10_0000).status != 0 {
        return Err(tag + 12);
    }
    rt::sys::handle_close(neighbour);
    Ok(())
}

// ---- MM6/MM7: decommit and protect against sibling threads ----

const D_READ: u64 = 1;
const D_ZERO: u64 = 3;
static D_PHASE: AtomicU64 = AtomicU64::new(0);
static D_READ_ACKS: AtomicU64 = AtomicU64::new(0);
static D_ZERO_ACKS: AtomicU64 = AtomicU64::new(0);
static D_FAIL: AtomicU64 = AtomicU64::new(0);

/// A worker: for each round, reads the page the main thread maps and expects the round's pattern; then, after the main thread has
/// decommitted it and given the frame to another VMO, expects zeros. A stale translation shows the frame's new owner's bytes.
extern "C" fn decommit_reader(_id: usize) -> ! {
    let (mut read_round, mut zero_round) = (0u64, 0u64);
    let mut spins = 0u64;
    loop {
        let ph = D_PHASE.load(Ordering::Acquire);
        let (round, state) = (ph >> 2, ph & 3);
        if state == D_READ && round > read_round {
            for _ in 0..40 {
                // SAFETY: X is mapped (read-only) by the main thread for the round.
                let got = unsafe { core::ptr::read_volatile(X as *const u64) };
                if got != pattern(round) {
                    let _ = D_FAIL.compare_exchange(0, round, Ordering::AcqRel, Ordering::Acquire);
                }
            }
            read_round = round;
            D_READ_ACKS.fetch_add(1, Ordering::AcqRel);
        } else if state == D_ZERO && round > zero_round {
            for _ in 0..40 {
                // SAFETY: as above (a decommitted page of a mapping faults in again as zeros).
                let got = unsafe { core::ptr::read_volatile(X as *const u64) };
                if got != 0 {
                    let _ = D_FAIL.compare_exchange(0, round, Ordering::AcqRel, Ordering::Acquire);
                }
            }
            zero_round = round;
            D_ZERO_ACKS.fetch_add(1, Ordering::AcqRel);
        }
        spins = spins.wrapping_add(1);
        relax(spins);
    }
}

fn spin_until(acks: &AtomicU64, want: u64) -> bool {
    let mut spins = 0u64;
    while acks.load(Ordering::Acquire) < want {
        spins += 1;
        if spins > 400_000_000 {
            return false;
        }
        relax(spins);
    }
    true
}

/// Two sibling threads read a page that the main thread decommits and whose frame it hands to another VMO, round after round. Exit code
/// 0, or the first failing round.
fn decommit_while_siblings_touch() -> i32 {
    let me = rt::sys::process_self().a1 as u64;
    #[allow(clippy::needless_range_loop)]
    for k in 0..2 {
        // SAFETY: only the address of the static stack is taken; each worker owns its own.
        let top = unsafe { core::ptr::addr_of_mut!(WORKER_STACKS.0[k]) } as u64 + 8192;
        let t = rt::sys::thread_on_stack(
            me,
            decommit_reader as *const () as usize as u64,
            top,
            k as u64,
        );
        if t.status != 0 {
            return 900 + (-(t.status as i64)) as i32;
        }
    }
    for round in 1..=ROUNDS {
        let v = rt::sys::vmo_create(1);
        if v.status != 0 {
            return 910;
        }
        let vmo = v.a1 as u64;
        if rt::sys::vmo_write(vmo, 0, pattern(round).to_le_bytes().as_ptr(), 8).status != 0 {
            return 911;
        }
        if rt::sys::process_map(me, vmo, X, 0, 4096, 1).status != 0 {
            return 912;
        }
        D_PHASE.store((round << 2) | D_READ, Ordering::Release);
        if !spin_until(&D_READ_ACKS, 2 * round) {
            return 920;
        }
        // the frame goes back, and another VMO is handed it (the freed frame is the next one this hart's cache gives)
        if rt::sys::vmo_decommit(vmo, 0, 4096).status != 0 {
            return 913;
        }
        let junk = rt::sys::vmo_create(1).a1 as u64;
        let _ = rt::sys::vmo_write(junk, 0, [0xee; 8].as_ptr(), 8);
        D_PHASE.store((round << 2) | D_ZERO, Ordering::Release);
        if !spin_until(&D_ZERO_ACKS, 2 * round) {
            return 921;
        }
        if rt::sys::process_unmap(me, X).status != 0 {
            return 914;
        }
        rt::sys::handle_close(vmo);
        rt::sys::handle_close(junk);
        if D_FAIL.load(Ordering::Acquire) != 0 {
            return D_FAIL.load(Ordering::Acquire) as i32;
        }
    }
    D_FAIL.load(Ordering::Acquire) as i32
}

const P_WRITE1: u64 = 1;
const P_WRITE2: u64 = 2;
static P_PHASE: AtomicU64 = AtomicU64::new(0);
static P_ACKS1: AtomicU64 = AtomicU64::new(0);
static P_ACKS2: AtomicU64 = AtomicU64::new(0);

/// A worker: writes its own word of the page when told (so its hart caches a writable translation), and again after the main thread
/// has taken write permission away. Once the protect has reached its hart the second write faults and ends the process.
extern "C" fn protect_writer(id: usize) -> ! {
    let mut done1 = false;
    let mut done2 = false;
    loop {
        let ph = P_PHASE.load(Ordering::Acquire);
        let word = (X + 8 * id as u64) as *mut u64;
        if ph == P_WRITE1 && !done1 {
            // SAFETY: X is mapped read-write by the main thread for this phase; each worker has its own word.
            unsafe { core::ptr::write_volatile(word, 0x11 + id as u64) };
            done1 = true;
            P_ACKS1.fetch_add(1, Ordering::AcqRel);
        } else if ph == P_WRITE2 && !done2 {
            // SAFETY: the page is read-only now: with the translation dropped this write faults, which is the test.
            unsafe { core::ptr::write_volatile(word, 0x22 + id as u64) };
            done2 = true;
            P_ACKS2.fetch_add(1, Ordering::AcqRel);
        }
        // (a bare spin on purpose, not `relax`: a writer switched out between its two writes would lose the writable translation the test
        // needs; at one hart each of the twenty processes costs a time slice or two, which is cheap)
        core::hint::spin_loop();
    }
}

/// Exit code: -1001 from the kernel when a worker's write faulted (as it must), 0 if the writes went through, 9xx if the protocol broke.
fn protect_while_siblings_write() -> i32 {
    let me = rt::sys::process_self().a1 as u64;
    #[allow(clippy::needless_range_loop)]
    for k in 0..2 {
        // SAFETY: only the address of the static stack is taken; each worker owns its own.
        let top = unsafe { core::ptr::addr_of_mut!(WORKER_STACKS.0[k]) } as u64 + 8192;
        let t = rt::sys::thread_on_stack(
            me,
            protect_writer as *const () as usize as u64,
            top,
            k as u64,
        );
        if t.status != 0 {
            return 900 + (-(t.status as i64)) as i32;
        }
    }
    let vmo = rt::sys::vmo_create(1).a1 as u64;
    if rt::sys::process_map(me, vmo, X, 0, 4096, 3).status != 0 {
        return 912;
    }
    P_PHASE.store(P_WRITE1, Ordering::Release);
    if !spin_until(&P_ACKS1, 2) {
        return 920;
    }
    if rt::sys::process_protect(me, X, 4096, 1).status != 0 {
        return 913;
    }
    P_PHASE.store(P_WRITE2, Ordering::Release);
    // (with the shootdown done, a worker faults here and the kernel ends the process)
    if !spin_until(&P_ACKS2, 2) {
        return 921;
    }
    0
}

// ---- S5e: churn ----

#[repr(align(16))]
struct ChurnStacks([[u8; 4096]; 4]);
static mut CHURN_STACKS: ChurnStacks = ChurnStacks([[0; 4096]; 4]);
static CHURN_BUSY: [AtomicU64; 4] = [
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
    AtomicU64::new(0),
];
static CHURN_DONE: AtomicU64 = AtomicU64::new(0);

extern "C" fn churn_worker(slot: usize) -> ! {
    CHURN_DONE.fetch_add(1, Ordering::AcqRel);
    CHURN_BUSY[slot].store(0, Ordering::Release);
    rt::sys::thread_exit(0)
}

/// Random object, memory and thread churn from one process (several of them run at once on
/// different harts); every call must behave. Exit code 0, or 100 + the operation that failed.
fn churn(seed: u64) -> i32 {
    // AC1: the kernel hands this program the root job in a startup message (the job churn below makes its jobs under it)
    if let Ok(env) = rt::startup::read() {
        rt::roots::take_from(&env);
    }
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut rnd = move |n: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % n
    };
    let me = rt::sys::process_self().a1 as u64;
    let buf = [0x42u8; 4096];
    let mut out = [0u8; 4096];
    for _ in 0..1500u32 {
        match rnd(8) {
            0 => {
                let c = rt::sys::channel_create();
                if c.status != 0 {
                    return 100;
                }
                let (a, b) = (c.a1 as u64, c.a2 as u64);
                if rt::sys::channel_write(a, buf.as_ptr(), 16, core::ptr::null(), 0).status != 0 {
                    return 101;
                }
                if rt::sys::channel_read(b, out.as_mut_ptr(), 4096, core::ptr::null_mut(), 0).status
                    != 0
                {
                    return 102;
                }
                rt::sys::handle_close(a);
                rt::sys::handle_close(b);
            }
            1 => {
                let v = rt::sys::vmo_create(4);
                if v.status != 0 {
                    return 110;
                }
                let vmo = v.a1 as u64;
                if rt::sys::vmo_write(vmo, 0, buf.as_ptr(), 4096).status != 0 {
                    return 111;
                }
                let at = rt::abi::user::STACK_ARENA_END + 0x1_0000_0000 + rnd(8) * 0x2_0000;
                let m = rt::sys::process_map(me, vmo, at, 0, 4 * 4096, 3);
                if m.status != 0 {
                    // (the status is in the code: a failure seen once in CI, T251)
                    return 1100 + (-(m.status as i64)) as i32;
                }
                // SAFETY: the page at `at` was just mapped read-write.
                unsafe { core::ptr::write_volatile(at as *mut u64, 7) };
                if rt::sys::process_unmap(me, at).status != 0 {
                    return 113;
                }
                rt::sys::handle_close(vmo);
            }
            2 => {
                let p = rt::sys::socket_create();
                if p.status != 0 {
                    return 120;
                }
                let (a, b) = (p.a1 as u64, p.a2 as u64);
                if rt::sys::socket_write(a, buf.as_ptr(), 100).status != 0 {
                    return 121;
                }
                if rt::sys::socket_read(b, out.as_mut_ptr(), 4096).status != 0 {
                    return 122;
                }
                rt::sys::handle_close(a);
                rt::sys::handle_close(b);
            }
            3 => {
                let e = rt::sys::event_create();
                if e.status != 0 {
                    return 130;
                }
                if rt::sys::object_signal(e.a1 as u64, 0, rt::abi::signals::USER_MASK & 0x0100_0000)
                    .status
                    != 0
                {
                    return 131;
                }
                rt::sys::handle_close(e.a1 as u64);
            }
            4 => {
                let port = rt::sys::port_create();
                let ev = rt::sys::event_create();
                if port.status != 0 || ev.status != 0 {
                    return 140;
                }
                let (p, e) = (port.a1 as u64, ev.a1 as u64);
                rt::sys::object_signal(e, 0, rt::abi::signals::USER_MASK & 0x0100_0000);
                if rt::sys::port_bind(p, e, rt::abi::signals::USER_MASK, 9).status != 0 {
                    return 141;
                }
                let w = rt::sys::port_wait(p, 0);
                if w.status != 0 {
                    return 142;
                }
                rt::sys::handle_close(p);
                rt::sys::handle_close(e);
            }
            5 => {
                // a short-lived sibling thread
                let slot = rnd(4) as usize;
                if CHURN_BUSY[slot]
                    .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    // SAFETY: the slot's stack is free (the flag was clear).
                    let top =
                        unsafe { core::ptr::addr_of_mut!(CHURN_STACKS.0[slot]) } as u64 + 4096;
                    let t = rt::sys::thread_on_stack(
                        me,
                        churn_worker as *const () as usize as u64,
                        top,
                        slot as u64,
                    );
                    if t.status != 0 {
                        CHURN_BUSY[slot].store(0, Ordering::Release);
                        return 150;
                    }
                    rt::sys::handle_close(t.a1 as u64);
                }
            }
            6 => {
                // T265 (T40's process and job churn): a job of its own with one to three processes that never start, each holding a
                // mapping of committed pages, ended one of three ways: a kill, the close of the last handle (kill on close), or a kill
                // of the whole job. A never-started process is torn down by the kernel's teardown thread (OLF3) while the others churn.
                let code = job_churn(rnd(3), rnd(3), buf.as_ptr());
                if code != 0 {
                    return code;
                }
            }
            _ => {
                rt::sys::thread_yield();
            }
        }
    }
    // let the workers finish before the process ends
    for _ in 0..1_000_000u32 {
        if CHURN_BUSY.iter().all(|b| b.load(Ordering::Acquire) == 0) {
            return 0;
        }
        rt::sys::thread_yield();
    }
    160
}

/// One round of the churn's process and job churn (`churn`, operation 6): `1 + extra` processes in a new job below the root, each with two
/// committed pages mapped, ended by `how` (0: `process_kill`, 1: closing the handle, 2: `job_kill`). 0, or 1700 + the step that failed
/// (1750 + the status of the map that failed).
fn job_churn(extra: u64, how: u64, page: *const u8) -> i32 {
    let root = rt::roots::job();
    if root.status != 0 {
        return 1700;
    }
    let root = root.a1 as u64;
    let j = rt::sys::job_create(root, &[u64::MAX; 8]);
    rt::sys::handle_close(root);
    if j.status != 0 {
        return 1701;
    }
    let j = j.a1 as u64;
    let mut ps = [0u64; 3];
    let n = 1 + extra as usize;
    for p in ps.iter_mut().take(n) {
        let r = rt::sys::process_create_in(j);
        if r.status != 0 {
            return 1702;
        }
        *p = r.a1 as u64;
        let v = rt::sys::vmo_create(2);
        if v.status != 0 {
            return 1703;
        }
        let vmo = v.a1 as u64;
        if rt::sys::vmo_write(vmo, 0, page, 4096).status != 0
            || rt::sys::vmo_write(vmo, 4096, page, 4096).status != 0
        {
            return 1704;
        }
        let m = rt::sys::process_map(
            *p,
            vmo,
            rt::abi::user::STACK_ARENA_END + 0x2_0000_0000,
            0,
            2 * 4096,
            3,
        );
        rt::sys::handle_close(vmo);
        if m.status != 0 {
            return 1750 + (-(m.status as i64)) as i32;
        }
    }
    match how {
        0 => {
            for &p in ps.iter().take(n) {
                if rt::sys::process_kill(p, 7).status != 0 {
                    return 1705;
                }
                rt::sys::handle_close(p);
            }
        }
        1 => {
            for &p in ps.iter().take(n) {
                if rt::sys::handle_close(p).status != 0 {
                    return 1706;
                }
            }
        }
        _ => {
            if rt::sys::job_kill(j, 7).status != 0 {
                return 1707;
            }
            for &p in ps.iter().take(n) {
                rt::sys::handle_close(p);
            }
        }
    }
    if rt::sys::handle_close(j).status != 0 {
        return 1708;
    }
    0
}

// --- floating point (slice A) ----------------------------------------------------------------------
// This program is built for the no-FPU user target, so the FP instructions are assembled with the
// `d` extension switched on for just these blocks.

fn fp_pattern(seed: u64) -> [u64; 32] {
    let mut p = [0u64; 32];
    for (i, v) in p.iter_mut().enumerate() {
        *v = (seed.wrapping_add(i as u64 + 1)).wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ ((i as u64) << 52);
    }
    p
}

/// Load `f0`-`f31` from `p` and set `fcsr`.
fn fp_load(p: &[u64; 32], fcsr: u32) {
    // SAFETY: only reads `p` and writes FP registers and `fcsr`; the kernel enables the unit on the
    // first instruction.
    unsafe {
        asm!(
            ".option push", ".option arch, +d",
            "fld f0, 0({p})", "fld f1, 8({p})", "fld f2, 16({p})", "fld f3, 24({p})",
            "fld f4, 32({p})", "fld f5, 40({p})", "fld f6, 48({p})", "fld f7, 56({p})",
            "fld f8, 64({p})", "fld f9, 72({p})", "fld f10, 80({p})", "fld f11, 88({p})",
            "fld f12, 96({p})", "fld f13, 104({p})", "fld f14, 112({p})", "fld f15, 120({p})",
            "fld f16, 128({p})", "fld f17, 136({p})", "fld f18, 144({p})", "fld f19, 152({p})",
            "fld f20, 160({p})", "fld f21, 168({p})", "fld f22, 176({p})", "fld f23, 184({p})",
            "fld f24, 192({p})", "fld f25, 200({p})", "fld f26, 208({p})", "fld f27, 216({p})",
            "fld f28, 224({p})", "fld f29, 232({p})", "fld f30, 240({p})", "fld f31, 248({p})",
            "fscsr {c}",
            ".option pop",
            p = in(reg) p.as_ptr(),
            c = in(reg) fcsr,
        );
    }
}

/// Read `f0`-`f31` into `out`; returns `fcsr`.
fn fp_store(out: &mut [u64; 32]) -> u32 {
    let c: u64;
    // SAFETY: only writes `out` and reads FP registers and `fcsr`.
    unsafe {
        asm!(
            ".option push", ".option arch, +d",
            "fsd f0, 0({p})", "fsd f1, 8({p})", "fsd f2, 16({p})", "fsd f3, 24({p})",
            "fsd f4, 32({p})", "fsd f5, 40({p})", "fsd f6, 48({p})", "fsd f7, 56({p})",
            "fsd f8, 64({p})", "fsd f9, 72({p})", "fsd f10, 80({p})", "fsd f11, 88({p})",
            "fsd f12, 96({p})", "fsd f13, 104({p})", "fsd f14, 112({p})", "fsd f15, 120({p})",
            "fsd f16, 128({p})", "fsd f17, 136({p})", "fsd f18, 144({p})", "fsd f19, 152({p})",
            "fsd f20, 160({p})", "fsd f21, 168({p})", "fsd f22, 176({p})", "fsd f23, 184({p})",
            "fsd f24, 192({p})", "fsd f25, 200({p})", "fsd f26, 208({p})", "fsd f27, 216({p})",
            "fsd f28, 224({p})", "fsd f29, 232({p})", "fsd f30, 240({p})", "fsd f31, 248({p})",
            "frcsr {c}",
            ".option pop",
            p = in(reg) out.as_mut_ptr(),
            c = out(reg) c,
        );
    }
    c as u32
}

/// Keep a private pattern in the FP registers for a while. Mode 0 mostly spins in user mode (timer
/// interrupts land on user instructions); mode 1 yields every round (the other way to lose the CPU).
/// Returns 0 if every register and `fcsr` always held this program's own values, else 1.
fn fp_keep(seed: u64, mode: u64) -> i32 {
    let mut want = fp_pattern(seed);
    let mut fcsr = (seed & 7) as u32; // a different rounding mode per program (the low bits stay clear)
    fp_load(&want, fcsr << 5);
    let until = rt::sys::clock_get() + 30;
    let mut round = 0u64;
    let mut got = [0u64; 32];
    while rt::sys::clock_get() < until {
        for _ in 0..2000 {
            core::hint::spin_loop();
        }
        if mode == 1 {
            rt::sys::thread_yield();
        }
        let c = fp_store(&mut got);
        if got != want || c != fcsr << 5 {
            return 1;
        }
        round += 1;
        if round.is_multiple_of(5) {
            // change the state (dirty the unit again) and keep going
            want = fp_pattern(seed.wrapping_add(round));
            fcsr = ((seed + round) & 7) as u32;
            fp_load(&want, fcsr << 5);
        }
    }
    0
}

/// First FP use: every register must read as zero.
fn fp_fresh() -> i32 {
    let mut got = [0u64; 32];
    let c = fp_store(&mut got);
    let nonzero = got.iter().filter(|&&v| v != 0).count() as i32;
    nonzero + if c != 0 { 100 } else { 0 }
}

static FP_THREAD_RESULT: [AtomicU32; 2] = [AtomicU32::new(99), AtomicU32::new(99)];

extern "C" fn fp_worker(k: usize) -> ! {
    let r = fp_keep(1000 + k as u64 * 77, 1) as u32;
    FP_THREAD_RESULT[k].store(r, Ordering::Release);
    rt::sys::thread_exit(0)
}

fn fp_threads() -> i32 {
    let me = rt::sys::process_self().a1 as u64;
    // (indexed on purpose: an iterator would make a reference to the `static mut`, and only its address may be taken)
    #[allow(clippy::needless_range_loop)]
    for k in 0..2usize {
        // SAFETY: only the address of the static stack is taken; each worker owns its own.
        let top = unsafe { core::ptr::addr_of_mut!(WORKER_STACKS.0[k]) } as u64 + 8192;
        let t = rt::sys::thread_on_stack(me, fp_worker as *const () as usize as u64, top, k as u64);
        if t.status != 0 {
            return 900;
        }
    }
    let mine = fp_keep(5, 0);
    for _ in 0..1_000_000u32 {
        if FP_THREAD_RESULT
            .iter()
            .all(|r| r.load(Ordering::Acquire) != 99)
        {
            let worst = FP_THREAD_RESULT
                .iter()
                .map(|r| r.load(Ordering::Acquire) as i32)
                .max()
                .unwrap_or(0);
            return mine.max(worst);
        }
        rt::sys::thread_yield();
    }
    901
}

// PL2: vector state. The user programs are built for rv64gc, so the vector instructions are assembled with the extension on for these blocks;
// the kernel enables the unit at the first one (an illegal instruction until then, `csrr vlenb` included).

/// The longest vector register this test handles (bytes), and the buffers: a pattern and a readback for each of three harts of threads.
const VMAX: usize = 256;
#[repr(align(16))]
struct VecBufs([[u8; 32 * VMAX]; 6]);
static mut VBUFS: VecBufs = VecBufs([[0; 32 * VMAX]; 6]);

fn vlenb() -> usize {
    let v: usize;
    // SAFETY: reads a vector CSR (the kernel enables the unit at the first use).
    unsafe { asm!("csrr {v}, 0xc22", v = out(reg) v) };
    v
}

fn vec_pattern(buf: &mut [u8], seed: u64) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b = (seed
            .wrapping_add(i as u64 + 1)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            >> 29) as u8;
    }
}

/// One round of the privacy test, in ONE assembly block (the user build is RVA23U64, so compiled code uses vector registers too and would
/// overwrite a pattern held across it): set `vl`/`vtype`, load `v0`-`v31` from `want`, set `vcsr`, spin without touching a vector register,
/// optionally yield (a system call: the thread is switched out and back, possibly on another hart), store the registers to `got`, and read
/// `vcsr`, `vl` and `vtype` back. Returns (`vl` as set, `vcsr`, `vl`, `vtype` as read back).
#[allow(clippy::too_many_arguments)] // one assembly block takes everything it needs: the buffers, the new state and the number of spins
fn vec_round(
    want: *const u8,
    got: *mut u8,
    vlenb: usize,
    avl: usize,
    vtype: u64,
    csr: u64,
    spins: u64,
    yield_after: bool,
) -> (u64, u64, u64, u64) {
    let (vl_set, c, vl, vt): (u64, u64, u64, u64);
    // SAFETY: reads and writes `32 * vlenb` bytes at `want` and `got` (the caller's buffers); the vector registers are not declared
    // clobbered: rustc takes no `vreg` operand without the V target feature, and code built without it (OD405) keeps nothing in them; the
    // system call preserves all registers but a0-a2 (declared clobbered).
    unsafe {
        asm!(
            ".option push",
            ".option arch, +v", // the program is built without the V target feature (OD405): the assembler is told here
            "vsetvl {vl_set}, {avl}, {vtype}",
            "mv {p}, {want}",
            "vl8re8.v v0, ({p})", "add {p}, {p}, {s}",
            "vl8re8.v v8, ({p})", "add {p}, {p}, {s}",
            "vl8re8.v v16, ({p})", "add {p}, {p}, {s}",
            "vl8re8.v v24, ({p})",
            "csrw vcsr, {csr}",
            "2:",
            "addi {spins}, {spins}, -1",
            "bnez {spins}, 2b",
            "beqz {y}, 3f",
            "jalr {lib}",
            "3:",
            "mv {p}, {got}",
            "vs8r.v v0, ({p})", "add {p}, {p}, {s}",
            "vs8r.v v8, ({p})", "add {p}, {p}, {s}",
            "vs8r.v v16, ({p})", "add {p}, {p}, {s}",
            "vs8r.v v24, ({p})",
            "csrr {c}, vcsr",
            "csrr {vl}, vl",
            "csrr {vt}, vtype",
            ".option pop",
            want = in(reg) want,
            got = in(reg) got,
            s = in(reg) vlenb * 8,
            avl = in(reg) avl,
            vtype = in(reg) vtype,
            csr = in(reg) csr,
            spins = inout(reg) spins => _,
            y = in(reg) yield_after as usize,
            p = out(reg) _,
            vl_set = out(reg) vl_set,
            c = out(reg) c,
            vl = out(reg) vl,
            vt = out(reg) vt,
            lib = in(reg) rt::library::entry(rt::abi::syscall::THREAD_YIELD),
            out("ra") _, out("a7") _,
            out("a0") _, out("a1") _, out("a2") _,
        );
    }
    (vl_set, c, vl, vt)
}

/// Keep a private pattern in the vector registers, `vcsr`, `vl` and `vtype` for a while (`slot` picks the buffers: one per thread). Returns 0 if
/// everything always held this program's own values, else 1.
fn vec_keep(seed: u64, mode: u64, slot: usize) -> i32 {
    let n = vlenb();
    if n == 0 || n > VMAX || !n.is_power_of_two() {
        return 800;
    }
    // SAFETY: only the addresses of this thread's two buffers are taken.
    let (want, got) = unsafe {
        let b = core::ptr::addr_of_mut!(VBUFS.0);
        (
            core::slice::from_raw_parts_mut((b as *mut u8).add(2 * slot * 32 * VMAX), 32 * n),
            core::slice::from_raw_parts_mut((b as *mut u8).add((2 * slot + 1) * 32 * VMAX), 32 * n),
        )
    };
    let until = rt::sys::clock_get() + 30;
    let mut round = 0u64;
    while rt::sys::clock_get() < until {
        // a new pattern, element width, length and `vcsr` every round, so a stale restore cannot pass
        let cur = seed.wrapping_add(round);
        vec_pattern(want, cur);
        let (avl, vtype, csr) = (
            1 + (cur % 7) as usize,
            ((cur >> 3) & 3) << 3 | 0xc0,
            cur & 7,
        );
        let (vl_set, c, vl, vt) = vec_round(
            want.as_ptr(),
            got.as_mut_ptr(),
            n,
            avl,
            vtype,
            csr,
            2000,
            mode == 1,
        );
        if got[..] != want[..] || c != csr || vl != vl_set || vt != vtype {
            return 1;
        }
        round += 1;
    }
    0
}

/// First vector use: every register, `vcsr`, `vl` and `vtype` must read as zero. Run on a thread whose entry is assembly that executes a vector
/// instruction first: compiled code (the user build is RVA23U64) may already have used the vector unit in this process, and a thread of its
/// own starts with the unit off. The thread stores what it saw in `VFRESH` and signals through its last word.
fn vec_fresh() -> i32 {
    let me = rt::sys::process_self().a1 as u64;
    // SAFETY: only addresses of statics are taken; the thread writes `VFRESH` and its buffer, and this thread reads them after the done flag.
    let (res, buf) = unsafe {
        (
            core::ptr::addr_of_mut!(VFRESH) as *mut u64,
            (core::ptr::addr_of_mut!(VBUFS.0) as *mut u8).add(5 * 32 * VMAX),
        )
    };
    // SAFETY: as above.
    unsafe {
        res.write_volatile(buf as u64);
        for k in 1..6 {
            res.add(k).write_volatile(0);
        }
    }
    // SAFETY: written before the thread that reads it exists.
    unsafe { VFRESH_EXIT = rt::library::entry(rt::abi::syscall::THREAD_EXIT) };
    // SAFETY: only the address of the static stack is taken (the thread's entry uses no stack).
    let top = unsafe { core::ptr::addr_of_mut!(WORKER_STACKS.0[0]) } as u64 + 8192;
    let t = rt::sys::thread_on_stack(
        me,
        vec_fresh_thread as *const () as usize as u64,
        top,
        res as u64,
    );
    if t.status != 0 {
        return 900;
    }
    for _ in 0..1_000_000u32 {
        // SAFETY: reads the done flag the thread writes last.
        if unsafe { res.add(5).read_volatile() } == 1 {
            break;
        }
        rt::sys::thread_yield();
    }
    // SAFETY: as above.
    let r: [u64; 6] = unsafe { core::array::from_fn(|k| res.add(k).read_volatile()) };
    let n = r[1] as usize;
    if r[5] != 1 || n == 0 || n > VMAX {
        return 800;
    }
    // SAFETY: the buffer the thread stored into, `32 * n` bytes of it.
    let got = unsafe { core::slice::from_raw_parts(buf, 32 * n) };
    let nonzero = got.iter().filter(|&&b| b != 0).count() as i32;
    nonzero + if r[2] | r[3] | r[4] != 0 { 10_000 } else { 0 }
}

/// [buffer address, vlenb, vcsr, vl, vtype, done] as the fresh thread leaves them.
static mut VFRESH: [u64; 6] = [0; 6];

extern "C" {
    fn vec_fresh_thread(arg: usize) -> !;
}

core::arch::global_asm!(
    ".option push",
    ".option arch, +v", // the program is built without the V target feature (OD405): the assembler is told here
    ".section .text.vec_fresh_thread,\"ax\",@progbits",
    ".globl vec_fresh_thread",
    "vec_fresh_thread:",
    "csrr t0, vlenb", // the first vector instruction this thread executes: the kernel enables the unit here, from zeros
    "ld t1, 0(a0)",
    "slli t2, t0, 3",
    "mv t3, t1",
    "vs8r.v v0, (t3)",
    "add t3, t3, t2",
    "vs8r.v v8, (t3)",
    "add t3, t3, t2",
    "vs8r.v v16, (t3)",
    "add t3, t3, t2",
    "vs8r.v v24, (t3)",
    "csrr t4, vcsr",
    "sd t4, 16(a0)",
    "csrr t4, vl",
    "sd t4, 24(a0)",
    "csrr t4, vtype",
    "sd t4, 32(a0)",
    "sd t0, 8(a0)",
    "fence w, w",
    "li t4, 1",
    "sd t4, 40(a0)",
    "li a0, 0",
    "la t0, VFRESH_EXIT",
    "ld t0, 0(t0)",
    "jr t0",
    ".option pop",
);

/// The library's `thread_exit` entry, for the fresh thread above (which has no registers to spare for it).
#[no_mangle]
static mut VFRESH_EXIT: usize = 0;

/// Edge states: the first vector instruction is a `vsetvli` (not a CSR read); an illegal `vtype` (`vill`) and a non-zero `vstart` survive a trap
/// (a yield). Each is one assembly block, with the system call inside it: compiled code in between could use the vector unit and change the
/// state (the user build is RVA23U64). Returns 0 or a code for the first thing that was wrong.
fn vec_edges() -> i32 {
    let (vl, vt): (u64, u64);
    // SAFETY: only changes `vl` and `vtype` (the first vector instruction is `vsetvli`); the system call preserves all registers but a0-a2.
    unsafe {
        asm!(
            ".option push",
            ".option arch, +v", // the program is built without the V target feature (OD405): the assembler is told here
            "vsetvl {t}, {avl}, {vtype}",
            "csrr {vl}, vl",
            "csrr {vt}, vtype",
            ".option pop",
            t = out(reg) _,
            avl = in(reg) 3usize,
            vtype = in(reg) (2u64 << 3) | 0xc0,
            vl = out(reg) vl,
            vt = out(reg) vt,
        );
    }
    if vl != 3 || vt >> 63 != 0 {
        return 1;
    }
    let (vl, vt, vl2, vt2): (u64, u64, u64, u64);
    // SAFETY: an illegal `vtype` (a reserved bit) sets `vill` and clears `vl`; then a yield (the thread may be switched out, and back on another
    // hart) and the state is read again.
    unsafe {
        asm!(
            ".option push",
            ".option arch, +v", // the program is built without the V target feature (OD405): the assembler is told here
            "vsetvl zero, zero, {bad}",
            "csrr {vl}, vl",
            "csrr {vt}, vtype",
            "jalr {lib}",
            "csrr {vl2}, vl",
            "csrr {vt2}, vtype",
            ".option pop",
            bad = in(reg) 1u64 << 8,
            vl = out(reg) vl,
            vt = out(reg) vt,
            vl2 = out(reg) vl2,
            vt2 = out(reg) vt2,
            lib = in(reg) rt::library::entry(rt::abi::syscall::THREAD_YIELD),
            out("ra") _, out("a7") _,
            out("a0") _, out("a1") _, out("a2") _,
        );
    }
    if vt >> 63 != 1 || vl != 0 {
        return 2;
    }
    if vt2 >> 63 != 1 || vl2 != 0 {
        return 3;
    }
    let (v1, v2): (u64, u64);
    // SAFETY: writes `vstart` (the element a trapped vector instruction resumes at), yields, and reads it back; clears it again.
    unsafe {
        asm!(
            ".option push",
            ".option arch, +v", // the program is built without the V target feature (OD405): the assembler is told here
            "csrw vstart, {two}",
            "jalr {lib}",
            "csrr {v1}, vstart",
            "jalr {lib}",
            "csrr {v2}, vstart",
            "csrw vstart, zero",
            ".option pop",
            two = in(reg) 2u64,
            v1 = out(reg) v1,
            v2 = out(reg) v2,
            lib = in(reg) rt::library::entry(rt::abi::syscall::THREAD_YIELD),
            out("ra") _, out("a7") _,
            out("a0") _, out("a1") _, out("a2") _,
        );
    }
    if v1 != 2 || v2 != 2 {
        return 4;
    }
    0
}

/// First vector instruction is a vector load (a whole-register load from a zeroed buffer): the unit must be enabled by it too.
fn vec_load_first() -> i32 {
    // SAFETY: only the address of the last buffer is taken; the load reads 16 bytes at most (one register, at least 16 bytes long).
    let p = unsafe { core::ptr::addr_of_mut!(VBUFS.0) as *mut u8 }.wrapping_add(5 * 32 * VMAX);
    // SAFETY: reads one vector register's worth of the buffer and writes `v0`.
    unsafe {
        asm!(".option push", ".option arch, +v", "vl1re8.v v0, ({p})", ".option pop", p = in(reg) p)
    };
    0
}

#[repr(align(4096))]
struct Page(#[allow(dead_code)] [u8; 4096]);
static mut CBO_PAGE: Page = Page([0; 4096]);

/// PL3: `c[i] = a[i] + b[i]` over 100 words, strip-mined with `vsetvli`, then `cbo.zero` on the first block of a page. Returns 0 if both worked.
fn rva23_loop_and_cbo() -> i32 {
    let a: [u32; 100] = core::array::from_fn(|i| i as u32);
    let b: [u32; 100] = core::array::from_fn(|i| 3 * i as u32);
    let mut c = [0u32; 100];
    let (mut pa, mut pb, mut pc, mut n) = (a.as_ptr(), b.as_ptr(), c.as_mut_ptr(), 100usize);
    // SAFETY: reads `a` and `b` and writes `c`, 100 words each, in strips of `vl` words; the vector unit is enabled by the first instruction.
    unsafe {
        asm!(
            ".option push",
            ".option arch, +v", // the program is built without the V target feature (OD405): the assembler is told here
            "1:",
            "vsetvli {vl}, {n}, e32, m1, ta, ma",
            "vle32.v v0, ({a})",
            "vle32.v v1, ({b})",
            "vadd.vv v2, v0, v1",
            "vse32.v v2, ({c})",
            "slli {t}, {vl}, 2",
            "add {a}, {a}, {t}",
            "add {b}, {b}, {t}",
            "add {c}, {c}, {t}",
            "sub {n}, {n}, {vl}",
            "bnez {n}, 1b",
            ".option pop",
            a = inout(reg) pa, b = inout(reg) pb, c = inout(reg) pc, n = inout(reg) n,
            vl = out(reg) _, t = out(reg) _,
        );
    }
    let _ = (pa, pb, pc, n);
    if (0..100).any(|i| c[i] != 4 * i as u32) {
        return 1;
    }
    // SAFETY: only the address of the static page is taken; it is written here by this thread alone.
    let page = unsafe {
        core::slice::from_raw_parts_mut(core::ptr::addr_of_mut!(CBO_PAGE) as *mut u8, 4096)
    };
    page.fill(0xff);
    // SAFETY: `cbo.zero` zeroes the cache block that holds the address (it needs Zicboz and the kernel's `senvcfg.CBZE`).
    unsafe { asm!("cbo.zero 0({p})", p = in(reg) page.as_mut_ptr()) };
    if page[..64].iter().any(|&x| x != 0) || page[256..].iter().any(|&x| x != 0xff) {
        return 2;
    }
    0
}

static VEC_THREAD_RESULT: [AtomicU32; 2] = [AtomicU32::new(99), AtomicU32::new(99)];

extern "C" fn vec_worker(k: usize) -> ! {
    let r = vec_keep(1000 + k as u64 * 77, 1, 1 + k) as u32;
    VEC_THREAD_RESULT[k].store(r, Ordering::Release);
    rt::sys::thread_exit(0)
}

fn vec_threads() -> i32 {
    let me = rt::sys::process_self().a1 as u64;
    #[allow(clippy::needless_range_loop)]
    for k in 0..2usize {
        // SAFETY: only the address of the static stack is taken; each worker owns its own.
        let top = unsafe { core::ptr::addr_of_mut!(WORKER_STACKS.0[k]) } as u64 + 8192;
        let t =
            rt::sys::thread_on_stack(me, vec_worker as *const () as usize as u64, top, k as u64);
        if t.status != 0 {
            return 900;
        }
    }
    let mine = vec_keep(5, 0, 0);
    for _ in 0..1_000_000u32 {
        if VEC_THREAD_RESULT
            .iter()
            .all(|r| r.load(Ordering::Acquire) != 99)
        {
            let worst = VEC_THREAD_RESULT
                .iter()
                .map(|r| r.load(Ordering::Acquire) as i32)
                .max()
                .unwrap_or(0);
            return mine.max(worst);
        }
        rt::sys::thread_yield();
    }
    901
}

#[inline(never)] // (T266: its buffers stay out of the frame of `main`, where child threads start on 16 KiB stacks)
fn socket_hand() -> i32 {
    use rt::abi::signals as sig;
    let reply = |tag: u8, a: u32, b: i32, c: u32, h: Option<u64>| {
        let mut m = [0u8; 13];
        m[0] = tag;
        m[1..5].copy_from_slice(&a.to_le_bytes());
        m[5..9].copy_from_slice(&b.to_le_bytes());
        m[9..13].copy_from_slice(&c.to_le_bytes());
        let hs = [h.unwrap_or(0)];
        rt::sys::channel_write(
            rt::BOOTSTRAP,
            m.as_ptr(),
            m.len(),
            hs.as_ptr(),
            usize::from(h.is_some()),
        );
    };
    let mut kept = 0u64;
    let mut sent = 0u64; // (the stream offset of the next 'P' byte)
    let mut hash = 2_166_136_261u32; // (FNV-1a's offset basis: the running hash of 'Q')
    loop {
        let w = rt::sys::object_wait(rt::BOOTSTRAP, sig::READABLE | sig::PEER_CLOSED, u64::MAX);
        let mut m = [0u8; 8];
        let mut h = [0u64; 1];
        let r = rt::sys::channel_read(rt::BOOTSTRAP, m.as_mut_ptr(), 8, h.as_mut_ptr(), 1);
        if r.status != 0 {
            if w.a1 as u32 & sig::PEER_CLOSED != 0 {
                return 0;
            }
            continue;
        }
        match m[0] {
            b'C' => {
                let p = rt::sys::socket_create();
                if p.status != 0 {
                    reply(b'C', 0, p.status as i32, 0, None);
                    continue;
                }
                kept = p.a1 as u64;
                reply(b'C', 0, 0, 0, Some(p.a2 as u64));
            }
            b'H' => {
                if r.a2 == 1 {
                    kept = h[0];
                }
                reply(b'H', 0, 0, 0, None);
            }
            b'W' => {
                let block = [7u8; 1024];
                let (mut done, mut last) = (0u32, 0i32);
                for _ in 0..usize::from(m[1]) * 4 {
                    // (m[1] counts 4 KiB units; writes go in 1 KiB pieces so a short write shows)
                    let mut left = 1024;
                    while left > 0 {
                        let w = rt::sys::socket_write(kept, block.as_ptr(), left);
                        last = w.status as i32;
                        if w.status != 0 {
                            break;
                        }
                        done += w.a1 as u32;
                        left -= w.a1;
                    }
                    if last != 0 {
                        break;
                    }
                }
                reply(
                    b'W',
                    done,
                    last,
                    rt::sys::object_signals(kept).a1 as u32,
                    None,
                );
            }
            b'R' => {
                let mut buf = [0u8; 1024];
                let mut total = 0u32;
                loop {
                    let r = rt::sys::socket_read(kept, buf.as_mut_ptr(), 1024);
                    if r.status != 0 || r.a1 == 0 {
                        break;
                    }
                    total += r.a1 as u32;
                }
                reply(b'R', total, 0, 0, None);
            }
            b'Q' => {
                // (NR15) like 'R', but the bytes are folded into a running FNV-1a hash that the answer carries, and the answer's status is how the
                // last read ended (0: nothing more now; PEER_CLOSED: the far end is closed and the queue is empty), so a test checks that
                // every byte arrived in order and how the stream ended
                let mut buf = [0u8; 1024];
                let mut total = 0u32;
                let mut last = 0i32;
                loop {
                    let r = rt::sys::socket_read(kept, buf.as_mut_ptr(), 1024);
                    if r.status != 0 {
                        last = if r.status as i32 == rt::abi::status::Status::ShouldWait.code() {
                            0
                        } else {
                            r.status as i32
                        };
                        break;
                    }
                    if r.a1 == 0 {
                        break;
                    }
                    for &b in &buf[..r.a1] {
                        hash = (hash ^ u32::from(b)).wrapping_mul(16_777_619);
                    }
                    total += r.a1 as u32;
                }
                reply(b'Q', total, last, hash, None);
            }
            b'P' => {
                // (T266) like 'W', but the bytes are the stream pattern at their offset (`stream_byte`), so the reader can check every byte
                let mut block = [0u8; 1024];
                let (mut done, mut last) = (0u32, 0i32);
                let want = u64::from(m[1]) * 4096;
                while u64::from(done) < want {
                    let n = 1024.min((want - u64::from(done)) as usize);
                    for (i, b) in block[..n].iter_mut().enumerate() {
                        *b = stream_byte(sent + i as u64);
                    }
                    let w = rt::sys::socket_write(kept, block.as_ptr(), n);
                    last = w.status as i32;
                    if w.status != 0 {
                        break;
                    }
                    done += w.a1 as u32;
                    sent += w.a1 as u64;
                }
                reply(b'P', done, last, 0, None);
            }
            b'K' => {
                // (T266) a channel pair: this hand keeps one end, the other goes back
                let p = rt::sys::channel_create();
                if p.status != 0 {
                    reply(b'K', 0, p.status as i32, 0, None);
                    continue;
                }
                kept = p.a1 as u64;
                reply(b'K', 0, 0, 0, Some(p.a2 as u64));
            }
            b'M' => hand_send_messages(kept, m[1]),
            b'S' => hand_serve_calls(kept),
            b'X' => return 0,
            _ => {}
        }
    }
}

/// T266, the socket hand's 'M': write `n` messages on `ch`: message i is `msg_len(i)` bytes of `msg_byte(i, offset)` with two fresh events; a
/// full queue or a job at its IPC limit is waited out, and a closed peer ends it. (Not inlined: its 64 KiB buffer must not be in the frame of
/// `main`, which every child thread of this image starts in, on a stack of 16 KiB.)
#[inline(never)]
fn hand_send_messages(ch: u64, n: u8) {
    let mut buf = [0u8; 64 * 1024];
    for i in 0..u32::from(n) {
        let len = msg_len(i);
        for (o, b) in buf[..len].iter_mut().enumerate() {
            *b = msg_byte(i, o);
        }
        if !send_with_two_events(ch, 0, &buf[..len]) {
            break;
        }
    }
}

/// T266, the socket hand's 'S': serve `channel_call`s on `ch` until the peer closes: a request is (txid, i); the reply (by the request's reply id) is message i with the
/// txid in its first four bytes, and two fresh events. (Not inlined, as `hand_send_messages`.)
#[inline(never)]
fn hand_serve_calls(ch: u64) {
    use rt::abi::signals as sig;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let w = rt::sys::object_wait(ch, sig::READABLE | sig::PEER_CLOSED, u64::MAX);
        let mut req = [0u8; 8];
        let r = rt::sys::channel_read(ch, req.as_mut_ptr(), 8, core::ptr::null_mut(), 0);
        if r.status != 0 {
            if w.a1 as u32 & sig::PEER_CLOSED != 0 {
                return;
            }
            continue;
        }
        let i = u32::from_le_bytes([req[4], req[5], req[6], req[7]]);
        let len = msg_len(i);
        for (o, b) in buf[..len].iter_mut().enumerate() {
            *b = msg_byte(i, o);
        }
        buf[..4].copy_from_slice(&req[..4]);
        if !send_with_two_events(ch, r.a3 as u64, &buf[..len]) {
            return;
        }
    }
}

/// Write `bytes` with two fresh events on `ch`, waiting out a full queue or a job at its limit. False when the peer has closed (or
/// the events cannot be made).
fn send_with_two_events(ch: u64, reply_id: u64, bytes: &[u8]) -> bool {
    use rt::abi::signals as sig;
    let (a, b) = (rt::sys::event_create(), rt::sys::event_create());
    if a.status != 0 || b.status != 0 {
        return false;
    }
    let hs = [a.a1 as u64, b.a1 as u64];
    loop {
        // (a reply, when `reply_id` is not 0: a call that has ended answers CALLER_GONE and closes the handles, which is the end of this one)
        let w = if reply_id == 0 {
            rt::sys::channel_write(ch, bytes.as_ptr(), bytes.len(), hs.as_ptr(), 2)
        } else {
            rt::sys::channel_reply(ch, reply_id, bytes.as_ptr(), bytes.len(), hs.as_ptr(), 2)
        };
        if w.status == 0 || w.status == rt::abi::status::Status::CallerGone as i32 {
            return true;
        }
        use rt::abi::status::Status as St;
        let waitable = w.status == St::ShouldWait as i32
            || w.status == St::NoMemory as i32
            || w.status == St::Quota as i32;
        if !waitable || rt::sys::object_signals(ch).a1 as u32 & sig::PEER_CLOSED != 0 {
            rt::sys::handle_close(hs[0]);
            rt::sys::handle_close(hs[1]);
            return false;
        }
        rt::io::nap(1);
    }
}

// ---- T306: REPLACE against sibling readers ----

/// Pages of the mapping `replace_while_siblings_read` replaces.
const R_PAGES: u64 = 8;
/// Its rounds (a third of the other sibling tests': a round replaces eight pages and waits for six read passes, 10 s of the suite at 300).
const R_ROUNDS: u64 = 100;
/// The round whose mapping is at X: `pattern(round)` in the first word of every page.
static R_ROUND: AtomicU64 = AtomicU64::new(0);
/// Read passes over the mapping finished, by both workers.
static R_PASSES: AtomicU64 = AtomicU64::new(0);
/// The first round in which a worker read a word that was neither the mapping it began under nor a later one.
static R_FAIL: AtomicU64 = AtomicU64::new(0);

/// A worker: reads the first word of every page of the mapping at X, over and over. Each word must be the pattern of a round from the one
/// the pass began under (the old mapping, while the replacement is under way) to the one after it ended: a hole would fault (and end the
/// process with -1001), and a stale translation of a freed frame would read the junk written into it.
extern "C" fn replace_reader(_id: usize) -> ! {
    let mut spins = 0u64;
    loop {
        let before = R_ROUND.load(Ordering::Acquire);
        let mut seen = [0u64; R_PAGES as usize];
        for (p, s) in seen.iter_mut().enumerate() {
            // SAFETY: the range [X, X + R_PAGES pages) is mapped readable throughout: REPLACE swaps the mapping in place, never leaving a hole.
            *s = unsafe { core::ptr::read_volatile((X + p as u64 * 4096) as *const u64) };
        }
        let after = R_ROUND.load(Ordering::Acquire);
        for &got in &seen {
            let round = (got & 0xffff_ffff_ffff) / 0x0101_0101;
            // (the round is stored just after the swap: a pass may see the new mapping before it says so)
            let ok = got >> 48 == 0x5eed
                && got == pattern(round)
                && round >= before
                && round <= after + 1;
            if !ok {
                let _ =
                    R_FAIL.compare_exchange(0, before.max(1), Ordering::AcqRel, Ordering::Acquire);
            }
        }
        R_PASSES.fetch_add(1, Ordering::AcqRel);
        spins = spins.wrapping_add(1);
        relax(spins);
    }
}

/// T306: `process_map` with REPLACE swaps a mapping that two sibling threads are reading, round after round: they read the old contents or
/// the new, never a hole (a fault ends the process with -1001) and never a frame the old VMO gave back (its handle is closed, so the
/// replacement frees it, and junk is written into fresh VMOs to reuse it). Exit code 0, the first failing round, or 9xx.
fn replace_while_siblings_read() -> i32 {
    let me = rt::sys::process_self().a1 as u64;
    let fill = |round: u64| -> Option<u64> {
        let v = rt::sys::vmo_create(R_PAGES);
        if v.status != 0 {
            return None;
        }
        let vmo = v.a1 as u64;
        for p in 0..R_PAGES {
            if rt::sys::vmo_write(vmo, p * 4096, pattern(round).to_le_bytes().as_ptr(), 8).status
                != 0
            {
                return None;
            }
        }
        Some(vmo)
    };
    let Some(first) = fill(0) else { return 910 };
    if rt::sys::process_map(me, first, X, 0, R_PAGES * 4096, 1).status != 0 {
        return 912;
    }
    rt::sys::handle_close(first);
    #[allow(clippy::needless_range_loop)]
    for k in 0..2 {
        // SAFETY: only the address of the static stack is taken; each worker owns its own.
        let top = unsafe { core::ptr::addr_of_mut!(WORKER_STACKS.0[k]) } as u64 + 8192;
        let t = rt::sys::thread_on_stack(
            me,
            replace_reader as *const () as usize as u64,
            top,
            k as u64,
        );
        if t.status != 0 {
            return 900 + (-(t.status as i64)) as i32;
        }
    }
    for round in 1..=R_ROUNDS {
        let Some(vmo) = fill(round) else { return 911 };
        let passes = R_PASSES.load(Ordering::Acquire);
        // (the workers are reading while the mapping is swapped: wait until they are under way)
        if !spin_until(&R_PASSES, passes + 2) {
            return 920;
        }
        // (the workers fault the old pages back in while the call clears them: the kernel waits for them and goes on inside the call, OD419)
        let r = rt::sys::process_map(
            me,
            vmo,
            X,
            0,
            R_PAGES * 4096,
            1 | rt::abi::map_flags::REPLACE,
        );
        if r.status != 0 {
            return 913;
        }
        R_ROUND.store(round, Ordering::Release);
        rt::sys::handle_close(vmo);
        // junk in fresh frames: the old VMO's are the next ones handed out
        let junk = rt::sys::vmo_create(R_PAGES).a1 as u64;
        for p in 0..R_PAGES {
            let _ = rt::sys::vmo_write(junk, p * 4096, [0xee; 8].as_ptr(), 8);
        }
        let passes = R_PASSES.load(Ordering::Acquire);
        if !spin_until(&R_PASSES, passes + 4) {
            return 921;
        }
        rt::sys::handle_close(junk);
        if R_FAIL.load(Ordering::Acquire) != 0 {
            return R_FAIL.load(Ordering::Acquire) as i32;
        }
    }
    R_FAIL.load(Ordering::Acquire) as i32
}

/// T16 (the suite's memfsd tests): the mapper of a file. It is sent the file's VMO on the bootstrap channel, maps all of it (read-write when
/// the handle allows, else read-only) and answers `[1]` for read-write or `[0]` for read-only; then it obeys commands, each `[op, offset (8 bytes,
/// little-endian), value]`: `b'R'` loads the byte at `offset` of the mapping and answers it, `b'W'` stores `value` there and answers `[1]`. A touch the kernel
/// refuses (a page past a shrunk file's end) ends this process with a fault, which is what the test looks for. Exits 1 without a VMO, 2 when the
/// map is refused, 3 on a bad command.
fn cloned_signaller() -> i32 {
    // SAFETY: the parent mapped one readable page there before it started this process (the test says so, and a missing page ends the process).
    let h = unsafe { core::ptr::read_volatile(rt::abi::user::STACK_ARENA_END as *const u64) };
    match rt::sys::object_signal(h, 0, 1 << 24).status {
        0 => 0,
        s => 10 - s,
    }
}

/// OF4: the second process of the shared futex tests. The parent sends one message on the bootstrap channel, one byte of mapping permissions (3 read-write, 1
/// read-only) and a VMO handle; the child maps it, answers `[1]`, and then runs one **32-byte command** at a time, answering each with **12 bytes**
/// (`status: i32, a1: u32, a2: u32`). A command is `op: u8` at 0, `flags: u32` at 4 (the futex flags word), and the u32s `o1` at 8, `o2` at 12, `a` at 16, `b` at 20,
/// `c` at 24 (offsets are byte offsets into the mapping):
/// `b'W'` `futex_wait(o1, expected a, relative timeout b ms (0: poll), flags, bitset c)`; `b'K'` `futex_wake(o1, count a, flags, bitset c)` (a1 is the count);
/// `b'Q'` `futex_requeue(o1, o2, wake a, requeue b, expected c, flags)` (a1 woken, a2 moved); `b'L'` `futex_lock_pi(o1, relative timeout b ms, flags)`;
/// `b'U'` `futex_unlock_pi(o1, flags)` (the PI calls take the 64-bit, 8-aligned word at o1: OD289); `b'T'` store the 64-bit value `a | c << 32` at o1; `b'G'` load the 64-bit word at o1
/// (a1 its low half, a2 its high half); `b'D'` do `a` (`b'U'` unlock, `b'X'` exit now) at o1 after waiting `b` ms
/// (the reply to `b'D'` comes after a `b'U'`, and never after a `b'X'`); `b'F'` store `a` and `c` at o1 by turns, as fast as it can, for `b` ms or until the word
/// at o2 (32 bits) is not 0, the two 64-bit values being the words at o2 + 8 and o2 + 16 (a1 is how many stores: T335 slice D's rewriter of a PI word); `b'A'` touch every page of the mapping (a1 is how many); `b'H'` at priority `a`, sleep on o1 (with the flags)
/// until it is not 0, `b` ms at most, then spin for `c` ms or until the word at o2 is not 0 (a busy thread outside the tested process: OD284's inversion test; the
/// status is `thread_set_sched`'s, or a refused sleep's); `b'P'` at priority `a` (0: as it is), store an increasing 64-bit count at o1, sleeping `c` ms
/// between two stores (0: none), for `b` ms or until the word at o2 is not 0 (a1 is how many stores, a2 the longest store in ms: OMM2's writers that a
/// walk's fence holds off). The process ends when the channel closes or a command is not one of these.
fn space_unmapper() -> i32 {
    if rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX).status != 0 {
        return 1;
    }
    let (mut b, mut got) = ([0u8; 16], [0u64; 1]);
    let r = rt::sys::channel_read(rt::BOOTSTRAP, b.as_mut_ptr(), 16, got.as_mut_ptr(), 1);
    if r.status != 0 || r.a2 != 1 {
        return 1;
    }
    let word = |at: usize| {
        let mut w = [0u8; 8];
        w.copy_from_slice(&b[at..at + 8]);
        u64::from_le_bytes(w)
    };
    let (target, addr, len) = (got[0], word(0), word(8));
    rt::sys::channel_write(rt::BOOTSTRAP, b"r".as_ptr(), 1, core::ptr::null(), 0);
    if rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX).status != 0 {
        return 1;
    }
    let mut go = [0u8; 1];
    rt::sys::channel_read(rt::BOOTSTRAP, go.as_mut_ptr(), 1, core::ptr::null_mut(), 0);
    let r = rt::sys::process_unmap_range(target, addr, len);
    let st = (r.status as i32).to_le_bytes();
    rt::sys::channel_write(rt::BOOTSTRAP, st.as_ptr(), 4, core::ptr::null(), 0);
    0
}

fn futex_peer() -> i32 {
    static NEVER: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    if rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX).status != 0 {
        return 1;
    }
    let (mut b, mut got) = ([0u8; 4], [0u64; 1]);
    let r = rt::sys::channel_read(rt::BOOTSTRAP, b.as_mut_ptr(), 4, got.as_mut_ptr(), 1);
    if r.status != 0 || r.a2 != 1 {
        return 1;
    }
    let v = got[0];
    // (STR20: what is handed here may be a File, which shows its content's length: the pages that hold it are mapped, at least one. STR21: the sender's flags byte is the mapping's
    // flags, and carries `MAY_WAIT` when it sends a File or a pager's VMO: this program does not decide that by itself)
    let size = (rt::sys::bytes_held(v).a1 as u64).div_ceil(4096).max(1) * 4096;
    let me = rt::sys::process_self().a1 as u64;
    let m = rt::sys::process_map_anywhere(me, v, 0, size, u64::from(b[0]));
    if m.status != 0 {
        return 2;
    }
    let base = m.a1 as u64;
    rt::sys::channel_write(rt::BOOTSTRAP, [1u8].as_ptr(), 1, core::ptr::null(), 0);
    let word = |off: u32| (base + u64::from(off)) as *const u32;
    let word64 = |off: u32| (base + u64::from(off)) as *const u64;
    loop {
        if rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX).status != 0 {
            return 0;
        }
        let mut c = [0u8; 32];
        let r = rt::sys::channel_read(rt::BOOTSTRAP, c.as_mut_ptr(), 32, core::ptr::null_mut(), 0);
        if r.status != 0 {
            return 0;
        }
        let f = |at: usize| u32::from_le_bytes([c[at], c[at + 1], c[at + 2], c[at + 3]]);
        let (flags, o1, o2, a, bb, cc) = (u64::from(f(4)), f(8), f(12), f(16), f(20), f(24));
        let after = |ms: u32| {
            if ms == 0 {
                0
            } else {
                rt::sys::clock_get() + u64::from(ms)
            }
        };
        let (status, a1, a2) = match c[0] {
            b'W' => {
                let r = rt::sys::futex_wait_ext(word(o1), a, after(bb), flags, cc);
                (r.status, 0, 0)
            }
            b'K' => {
                let r = rt::sys::futex_wake_ext(word(o1), a, flags, cc);
                (r.status, r.a1 as u32, 0)
            }
            b'Q' => {
                let r = rt::sys::futex_requeue(word(o1), word(o2), a, bb, cc, flags);
                (r.status, r.a1 as u32, r.a2 as u32)
            }
            b'L' => {
                let r = rt::sys::futex_lock_pi_flags(word64(o1), after(bb), flags);
                (r.status, 0, 0)
            }
            b'U' => (
                rt::sys::futex_unlock_pi_flags(word64(o1), flags).status,
                0,
                0,
            ),
            b'T' => {
                // SAFETY: inside the mapping the test sized for it (a read-only mapping faults, which the test would see as the process ending).
                unsafe {
                    core::ptr::write_volatile(
                        word64(o1) as *mut u64,
                        u64::from(a) | u64::from(cc) << 32,
                    )
                };
                (0, 0, 0)
            }
            b'G' => {
                // SAFETY: as above.
                let v = unsafe { core::ptr::read_volatile(word64(o1)) };
                (0, v as u32, (v >> 32) as u32)
            }
            b'A' => {
                // (every page of the mapping touched: a translation of each, which a walk over the VMO's mappers then has to change)
                let mut p = 0u64;
                while p < size {
                    // SAFETY: inside the mapping.
                    unsafe { core::ptr::read_volatile((base + p) as *const u8) };
                    p += 4096;
                }
                (0, (size / 4096) as u32, 0)
            }
            b'M' => {
                // (every page of the mapping written, at its last byte, with what is there: a writable translation of each again, which a walk over the VMO's
                // mappers then has to change. 'A' only reads, and a read leaves a translation that an earlier walk made read-only as it is)
                let mut p = 4095u64;
                while p < size {
                    // SAFETY: inside the mapping, which the command's sender mapped writable.
                    unsafe {
                        let at = (base + p) as *mut u8;
                        core::ptr::write_volatile(at, core::ptr::read_volatile(at));
                    }
                    p += 4096;
                }
                (0, (size / 4096) as u32, 0)
            }
            b'F' => {
                // (one store a turn, the clock read between two: each value stands about as long as the other)
                let until = rt::sys::clock_get() + u64::from(bb);
                let mut n = 0u32;
                // SAFETY: as above (the two values at o2 + 8 and o2 + 16, which the test wrote before the command).
                let (va, vc) = unsafe {
                    (
                        core::ptr::read_volatile(word64(o2 + 8)),
                        core::ptr::read_volatile(word64(o2 + 16)),
                    )
                };
                // SAFETY: as above (the stop word at o2).
                while rt::sys::clock_get() < until
                    && unsafe { core::ptr::read_volatile(word(o2)) } == 0
                {
                    let v = if n.is_multiple_of(2) { va } else { vc };
                    // SAFETY: as above.
                    unsafe { core::ptr::write_volatile(word64(o1) as *mut u64, v) };
                    n = n.wrapping_add(1);
                }
                (0, n, 0)
            }
            b'H' => {
                // (a busy thread in a process of its own: at priority `a`, asleep on the word at o1 (with `flags`) until it is not 0, for `bb` ms at
                // most, then on the CPU for `cc` ms or until the word at o2 is set; the sleep is on a word of the peers' own VMO, so a walk over
                // another process's space does not hold it)
                let mut set = rt::sys::thread_set_sched(0, a as u8, 0).status;
                let deadline = after(bb);
                // (a sleep the kernel refuses, other than for a deadline passed or a word already set, is the answer: the test sees it)
                // SAFETY: as above (the go word at o1).
                while set == 0
                    && unsafe { core::ptr::read_volatile(word(o1)) } == 0
                    && rt::sys::clock_get() < deadline
                {
                    let w = rt::sys::futex_wait_ext(word(o1), 0, deadline, flags, u32::MAX).status;
                    if w != 0
                        && w != rt::abi::status::Status::TimedOut as i32
                        && w != rt::abi::status::Status::ShouldWait as i32
                    {
                        set = w;
                    }
                }
                let until = rt::sys::clock_get() + u64::from(cc);
                // SAFETY: as above (the stop word at o2).
                while rt::sys::clock_get() < until
                    && unsafe { core::ptr::read_volatile(word(o2)) } == 0
                {
                    core::hint::spin_loop();
                }
                (set, 0, 0)
            }
            b'P' => {
                // (a writer in a process of its own: each store may meet a walk's fence and sleep until the walk ends, so the longest is the wait)
                let set = if a == 0 {
                    0
                } else {
                    rt::sys::thread_set_sched(0, a as u8, 0).status
                };
                let until = rt::sys::clock_get() + u64::from(bb);
                let (mut n, mut longest) = (0u32, 0u64);
                // SAFETY: as above (the stop word at o2).
                while set == 0
                    && rt::sys::clock_get() < until
                    && unsafe { core::ptr::read_volatile(word(o2)) } == 0
                {
                    let t0 = rt::sys::clock_get();
                    n = n.wrapping_add(1);
                    // SAFETY: as above (an 8-aligned word inside a writable mapping).
                    unsafe { core::ptr::write_volatile(word64(o1) as *mut u64, u64::from(n)) };
                    longest = longest.max(rt::sys::clock_get() - t0);
                    if cc != 0 {
                        rt::sys::futex_wait(
                            NEVER.as_ptr(),
                            0,
                            rt::sys::clock_get() + u64::from(cc),
                        );
                    }
                }
                (set, n, longest.min(u64::from(u32::MAX)) as u32)
            }
            b'D' => {
                // (a sleep on a word nobody wakes: the wait ends by its deadline)
                rt::sys::futex_wait(NEVER.as_ptr(), 0, rt::sys::clock_get() + u64::from(bb));
                if a == u32::from(b'X') {
                    return 0;
                }
                (
                    rt::sys::futex_unlock_pi_flags(word64(o1), flags).status,
                    0,
                    0,
                )
            }
            _ => return 3,
        };
        let mut reply = [0u8; 12];
        reply[0..4].copy_from_slice(&status.to_le_bytes());
        reply[4..8].copy_from_slice(&a1.to_le_bytes());
        reply[8..12].copy_from_slice(&a2.to_le_bytes());
        rt::sys::channel_write(rt::BOOTSTRAP, reply.as_ptr(), 12, core::ptr::null(), 0);
    }
}

/// OF4: the child of `process_clone_region` (SHARE), started with NO_BOOTSTRAP. The parent put the address of the cloned region in the page at `STACK_ARENA_END`;
/// the child sleeps on the shared futex at that address plus 64 (up to ten seconds) and ends with the call's status (0: woken by the parent's wake).
fn cloned_futex_waiter() -> i32 {
    // SAFETY: the parent mapped one readable page there before it started this process (the test says so, and a missing page ends the process).
    let at = unsafe { core::ptr::read_volatile(rt::abi::user::STACK_ARENA_END as *const u64) };
    let r = rt::sys::futex_wait_ext(
        (at + 64) as *const u32,
        0,
        rt::sys::clock_get() + 10_000,
        rt::abi::futex_flags::SHARED,
        0,
    );
    r.status
}

fn file_mapper() -> i32 {
    if rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX).status != 0 {
        return 1;
    }
    let (mut b, mut got) = ([0u8; 4], [0u64; 1]);
    let r = rt::sys::channel_read(rt::BOOTSTRAP, b.as_mut_ptr(), 4, got.as_mut_ptr(), 1);
    if r.status != 0 || r.a2 != 1 {
        return 1;
    }
    let v = got[0];
    // (STR20: what a client is handed is a File, which shows its content's length: the pages that hold it are mapped, at least one)
    let size = (rt::sys::bytes_held(v).a1 as u64).div_ceil(4096).max(1) * 4096;
    let me = rt::sys::process_self().a1 as u64;
    let mut writable = 1u8;
    // (STR21: a File is mapped by a caller that asks for a mapping whose touch may wait for the file's server)
    let wait = rt::abi::map_flags::MAY_WAIT;
    let mut m = rt::sys::process_map_anywhere(me, v, 0, size, 3 | wait);
    if m.status != 0 {
        writable = 0;
        m = rt::sys::process_map_anywhere(me, v, 0, size, 1 | wait);
    }
    if m.status != 0 {
        return 2;
    }
    let base = m.a1 as u64;
    rt::sys::channel_write(rt::BOOTSTRAP, [writable].as_ptr(), 1, core::ptr::null(), 0);
    loop {
        if rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX).status != 0 {
            return 0;
        }
        let mut c = [0u8; 10];
        let r = rt::sys::channel_read(rt::BOOTSTRAP, c.as_mut_ptr(), 10, core::ptr::null_mut(), 0);
        if r.status != 0 {
            return 0;
        }
        let mut off = [0u8; 8];
        off.copy_from_slice(&c[1..9]);
        let at = (base + u64::from_le_bytes(off)) as *mut u8;
        let reply = match c[0] {
            // SAFETY: inside the mapping the test asked for, or deliberately not: a refused touch ends this process, which the test checks.
            b'R' => unsafe { core::ptr::read_volatile(at) },
            b'W' => {
                // SAFETY: as above.
                unsafe { core::ptr::write_volatile(at, c[9]) };
                1
            }
            // T317: store an increasing counter to the 8-byte word at `at` until a message comes (a store to a page whose write permission a
            // writeback has taken away is a fault that makes it dirty again), then answer with the last one
            b'H' => {
                let word = at.cast::<u64>();
                let mut i = 0u64;
                loop {
                    // SAFETY: as above (the test passes an 8-byte aligned offset inside the mapping).
                    unsafe { core::ptr::write_volatile(word, i) };
                    if i.is_multiple_of(64)
                        && rt::sys::object_signals(rt::BOOTSTRAP).a1 as u32
                            & rt::abi::signals::READABLE
                            != 0
                    {
                        break;
                    }
                    i += 1;
                }
                let mut stop = [0u8; 10];
                rt::sys::channel_read(
                    rt::BOOTSTRAP,
                    stop.as_mut_ptr(),
                    10,
                    core::ptr::null_mut(),
                    0,
                );
                rt::sys::channel_write(
                    rt::BOOTSTRAP,
                    i.to_le_bytes().as_ptr(),
                    8,
                    core::ptr::null(),
                    0,
                );
                continue;
            }
            _ => return 3,
        };
        rt::sys::channel_write(rt::BOOTSTRAP, [reply].as_ptr(), 1, core::ptr::null(), 0);
    }
}

/// T324 (OD254): the **fake swap backend** the suite's swap tests use, a swap pager in a NONPAGED job: its device is a table of one byte per slot (every page
/// the tests write holds one byte value, so a page is its byte), which lets the tests commit more memory than the machine has. The parent sends, over the bootstrap
/// channel, the request channel, the pager, the window VMO and the (unused here) handle of a VMO to wait on; the backend then serves requests until its channel
/// has no writer: a WRITE copies the window page's first byte (after checking that the page is that byte throughout) into the slot's cell, a READ fills the window page
/// from the cell, and either is answered with `swap_done`. A page that is not one byte throughout is answered with a failure status (the test that wants one).
fn swap_backend() -> i32 {
    use rt::abi::swap as sw;
    rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX);
    let mut m = [0u8; 16];
    let mut h = [0u64; 4];
    let r = rt::sys::channel_read(rt::BOOTSTRAP, m.as_mut_ptr(), 16, h.as_mut_ptr(), 4);
    if r.status != 0 || r.a2 != 3 {
        return -1;
    }
    let (ch, pager, window) = (h[0], h[1], h[2]);
    // (the slots: a byte each, a heap vector; a value 0 in `have` says the cell was never written)
    let slots = u64::from_le_bytes([m[0], m[1], m[2], m[3], m[4], m[5], m[6], m[7]]) as usize;
    let mut cell: alloc_free::Cells = alloc_free::Cells::new(slots);
    // (the window is mapped, and the pages are copied with plain loads and stores: a `vmo_read` or `vmo_write` of a page takes a frame of the kernel's heap for its
    // copy, which a machine at its floor of frames may refuse: the service that makes the room must not need any)
    let size = rt::sys::vmo_size(window).a1 as u64;
    let me = rt::sys::process_self().a1 as u64;
    let mapped = rt::sys::process_map_anywhere(me, window, 0, size, 3);
    if mapped.status != 0 {
        return -4;
    }
    let base = mapped.a1 as *mut u8;
    // (every page of it is touched now: a fault of the service for a frame would wait for the room it makes)
    for p in 0..size / 4096 {
        // SAFETY: the window is mapped read-write at `base` for `size` bytes, a multiple of the page size.
        unsafe { core::ptr::write_volatile(base.add((p * 4096) as usize), 0) };
    }
    let windows = size / 4096;
    // (bounded by what the parent does: the loop ends when the request channel has no writer, and the parent closes it or kills this process)
    loop {
        let w = rt::sys::object_wait(
            ch,
            rt::abi::signals::READABLE | rt::abi::signals::PEER_CLOSED,
            u64::MAX,
        );
        if w.status != 0 {
            return -2;
        }
        let mut b = [0u8; 40];
        let r = rt::sys::channel_read(ch, b.as_mut_ptr(), 40, core::ptr::null_mut(), 0);
        if r.status != 0 {
            // (nothing to read and the peer is gone: the kernel closed its end)
            return 0;
        }
        if r.a1 != 40 {
            continue;
        }
        let word = |i: usize| {
            u64::from_le_bytes([
                b[i * 8],
                b[i * 8 + 1],
                b[i * 8 + 2],
                b[i * 8 + 3],
                b[i * 8 + 4],
                b[i * 8 + 5],
                b[i * 8 + 6],
                b[i * 8 + 7],
            ])
        };
        let (kind, idx, slot) = (word(0), word(1), word(2) as usize);
        let mut status = 0i32;
        if idx >= windows {
            status = -4;
        } else if kind == sw::WRITE {
            // SAFETY: `idx` is below the window's pages, which are mapped read-write.
            let first = unsafe { core::ptr::read_volatile(base.add((idx * 4096) as usize)) };
            let mut uniform = true;
            for i in 1..4096 {
                // SAFETY: as above.
                if unsafe { core::ptr::read_volatile(base.add((idx * 4096) as usize + i)) } != first
                {
                    uniform = false;
                }
            }
            if uniform {
                cell.put(slot, first);
            } else {
                status = -10; // (not a page this device can keep)
            }
        } else if kind == sw::READ {
            match cell.get(slot) {
                Some(v) => {
                    for i in 0..4096 {
                        // SAFETY: as above.
                        unsafe {
                            core::ptr::write_volatile(base.add((idx * 4096) as usize + i), v)
                        };
                    }
                }
                None => status = -10,
            }
        } else {
            status = -4;
        }
        if rt::sys::swap_done(pager, idx, status).status != 0 {
            return -3;
        }
    }
}

/// The backend's table of cells: a page-aligned static is not needed, a fixed array of 32 Ki slots on the program's stack-free `static` is.
mod alloc_free {
    const MAX: usize = 1 << 15;
    pub struct Cells {
        n: usize,
    }
    static mut VALUES: [u8; MAX] = [0; MAX];
    static mut HAVE: [bool; MAX] = [false; MAX];
    impl Cells {
        /// (a swap backend must not fault once the machine is full of the pages it serves: its memory is all touched here, before it is asked for anything)
        pub fn new(n: usize) -> Cells {
            let mut at = 0;
            while at < MAX {
                // SAFETY: the backend is one thread, the only user of these statics, and `at` is below the length.
                unsafe {
                    core::ptr::write_volatile(&raw mut VALUES[at], 0);
                    core::ptr::write_volatile(&raw mut HAVE[at], false);
                }
                at += 4096;
            }
            Cells { n: n.min(MAX) }
        }
        pub fn put(&mut self, slot: usize, v: u8) {
            if slot < self.n {
                // SAFETY: the backend is one thread, the only user of these statics, and `slot` is below the length.
                unsafe {
                    VALUES[slot] = v;
                    HAVE[slot] = true;
                }
            }
        }
        pub fn get(&self, slot: usize) -> Option<u8> {
            if slot < self.n {
                // SAFETY: as above.
                unsafe { HAVE[slot].then_some(VALUES[slot]) }
            } else {
                None
            }
        }
    }
}

/// Mode 153: echo each request read on the bootstrap channel (a `channel_call` reply is made by the request's reply id, `a3` of its read), until
/// the peer closes. Exit 0.
fn call_server() -> i32 {
    use rt::abi::signals as sig;
    let mut buf = [0u8; 64];
    loop {
        rt::sys::object_wait(rt::BOOTSTRAP, sig::READABLE | sig::PEER_CLOSED, u64::MAX);
        let r = rt::sys::channel_read(
            rt::BOOTSTRAP,
            buf.as_mut_ptr(),
            buf.len(),
            core::ptr::null_mut(),
            0,
        );
        match r.status {
            0 => {
                rt::sys::channel_reply(
                    rt::BOOTSTRAP,
                    r.a3 as u64,
                    buf.as_ptr(),
                    r.a1,
                    core::ptr::null(),
                    0,
                );
            }
            s if s as i64 == i64::from(rt::abi::status::Status::ShouldWait.code()) => {}
            _ => return 0,
        }
    }
}

/// Mode 169: write `r` to the bootstrap channel by `channel_reply_wait` and wait for a request that never comes. Exit 1 if the call returns.
fn reply_and_wait_for_ever() -> i32 {
    let port = rt::sys::port_create().a1 as u64;
    rt::sys::port_bind(port, rt::BOOTSTRAP, rt::abi::signals::READABLE, 1);
    let mut packets = [rt::PortPacket::default(); 1];
    rt::sys::channel_reply_wait(rt::BOOTSTRAP, b"r", &[], port, &mut packets, u64::MAX);
    1
}

/// Mode 154: read the server's channel from the bootstrap channel, then `channel_call` it in a loop, looking (a read that does not wait) for a message
/// on the bootstrap channel between calls: `?` is answered with the number of calls made so far (eight bytes) and the calls go on; any other message is
/// answered likewise and the client exits 0. Exit 1: no server channel; 2: a
/// call failed.
fn call_client() -> i32 {
    use rt::abi::signals as sig;
    let mut buf = [0u8; 16];
    let mut got = [0u64; 1];
    rt::sys::object_wait(rt::BOOTSTRAP, sig::READABLE, u64::MAX);
    let r = rt::sys::channel_read(rt::BOOTSTRAP, buf.as_mut_ptr(), 16, got.as_mut_ptr(), 1);
    if r.status != 0 || r.a2 != 1 {
        return 1;
    }
    let server = got[0];
    let mut calls = 0u64;
    loop {
        let stop = rt::sys::channel_read(
            rt::BOOTSTRAP,
            buf.as_mut_ptr(),
            16,
            core::ptr::null_mut(),
            0,
        );
        if stop.status == 0 {
            rt::sys::channel_write(
                rt::BOOTSTRAP,
                calls.to_le_bytes().as_ptr(),
                8,
                core::ptr::null(),
                0,
            );
            // (`?` is a probe: the count so far is answered and the calls go on; anything else stops the client)
            if buf[0] != b'?' {
                return 0;
            }
        }
        let mut req = [0u8; 8];
        req[..4].copy_from_slice(&((calls as u32) | 1).to_le_bytes());
        let mut reply = [0u8; 8];
        let args = rt::CallArgs {
            req_bytes: req.as_ptr() as u64,
            req_handles: 0,
            req_nbytes: 8,
            req_nhandles: 0,
            rep_bytes: reply.as_mut_ptr() as u64,
            rep_handles: 0,
            rep_max_bytes: 8,
            rep_max_handles: 0,
            deadline: u64::MAX,
        };
        if rt::sys::channel_call(server, &args).status != 0 || reply != req {
            return 2;
        }
        calls += 1;
    }
}

/// Mode 155 (TTB3, the suite's `a_pending_register_write_slows_only_its_own_thread`): wait for one byte from the parent, make 1,000 rounds of a full-path
/// call (each return is one the parent counts with `debug_stat` 344), say `d` and wait to be killed.
fn full_path_rounds() -> i32 {
    let ev = rt::sys::event_create();
    if ev.status != 0 {
        return 1;
    }
    let ev = ev.a1 as u64;
    rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX);
    let mut b = [0u8; 1];
    let r = rt::sys::channel_read(rt::BOOTSTRAP, b.as_mut_ptr(), 1, core::ptr::null_mut(), 0);
    if r.status != 0 {
        return 2;
    }
    for _ in 0..1000 {
        let d = rt::sys::handle_duplicate(ev, 1u32 << 31);
        if d.status != 0 {
            return 3;
        }
        rt::sys::handle_close(d.a1 as u64);
    }
    rt::sys::channel_write(rt::BOOTSTRAP, b"d".as_ptr(), 1, core::ptr::null(), 0);
    loop {
        rt::sys::object_wait(rt::BOOTSTRAP, 1 << 24, u64::MAX);
    }
}

/// Mode 170 (the suite's `a_decommit_under_a_dying_mapper_keeps_the_books`, T349): it is sent a VMO on the bootstrap channel with its size in
/// pages, maps all of it, writes into every page, says `up`, and waits to be killed. Exits 1 without its VMO and 2 when the map is refused.
fn map_all_and_wait_for_ever() -> i32 {
    if rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::READABLE, u64::MAX).status != 0 {
        return 1;
    }
    let (mut b, mut got) = ([0u8; 8], [0u64; 1]);
    let r = rt::sys::channel_read(rt::BOOTSTRAP, b.as_mut_ptr(), 8, got.as_mut_ptr(), 1);
    if r.status != 0 || r.a2 != 1 {
        return 1;
    }
    let pages = u64::from_le_bytes(b);
    let me = rt::sys::process_self().a1 as u64;
    let m = rt::sys::process_map_anywhere(me, got[0], 0, pages * 4096, 3);
    if m.status != 0 {
        return 2;
    }
    for p in 0..pages {
        // SAFETY: the page is inside the read-write mapping of the VMO just made, which this process never unmaps.
        unsafe { core::ptr::write_volatile((m.a1 as u64 + p * 4096) as *mut u8, 1) };
    }
    rt::sys::channel_write(rt::BOOTSTRAP, b"up".as_ptr(), 2, core::ptr::null(), 0);
    loop {
        rt::sys::object_wait(rt::BOOTSTRAP, rt::abi::signals::PEER_CLOSED, u64::MAX);
    }
}

/// KLIM4: recursion 1,700 frames deep, each with a 4 KiB array of its own depth's pattern, checked after the calls below it returned: the pages the stack grew
/// into (16 at a time, committed by the fault) hold what was written.
fn stack_depth_check() -> i32 {
    #[inline(never)]
    fn down(depth: usize, max: usize) -> usize {
        let mut pad = [0u8; 4096];
        pad.fill(depth as u8 ^ 0x5a);
        core::hint::black_box(&mut pad);
        let below = if depth + 1 < max {
            down(depth + 1, max)
        } else {
            0
        };
        let ok = pad.iter().all(|&b| b == depth as u8 ^ 0x5a);
        core::hint::black_box(&pad);
        if ok && below == 0 {
            0
        } else if below != 0 {
            below
        } else {
            depth + 1
        }
    }
    down(0, 1700) as i32
}

/// 172: a thread that ends at once (its stack is the thing under test).
extern "C" fn big_stack_worker(_: u64, _: u64) -> ! {
    rt::sys::thread_exit(0)
}

/// KLIM4 follow-up: three threads in turn, each on a 130 MiB stack (more than the 128 MiB a slice of page tables covers): `thread_spawn` builds the tables
/// in slices, `thread_exit` frees them in slices, and the process ends with nothing owed. 0 when every one ran and was waited for.
fn big_stack_threads() -> i32 {
    let me = rt::sys::process_self().a1 as u64;
    for round in 0..3 {
        let rec = rt::SpawnArgs {
            entry: big_stack_worker as *const () as usize as u64,
            stack_bytes: 130 * 1024 * 1024,
            ..rt::SpawnArgs::default()
        };
        let t = rt::sys::thread_spawn(me, &rec);
        if t.status != 0 {
            return 900 + round;
        }
        let h = t.a1 as u64;
        let w = rt::sys::object_wait(
            h,
            rt::abi::signals::TERMINATED,
            rt::sys::clock_get() + 20_000,
        );
        rt::sys::handle_close(h);
        if w.status != 0 {
            return 910 + round;
        }
    }
    0
}

/// SKT2: a process that takes connections from a listener another process opened (behaviour 174). Commands on the bootstrap channel: `'L'` with a handle (a
/// duplicate of the listener's channel) and the port in bytes 1 and 2 makes the holder; `'R'` accepts until `idle` milliseconds (bytes 1 and 2) pass with
/// nothing to accept, reading the four-byte number each client wrote, and answers with the count, the `Accept` calls made, and the sum of the numbers.
fn accepter() -> i32 {
    use rt::abi::signals as sig;
    let reply = |tag: u8, a: u32, b: i32, c: u32| {
        let mut m = [0u8; 13];
        m[0] = tag;
        m[1..5].copy_from_slice(&a.to_le_bytes());
        m[5..9].copy_from_slice(&b.to_le_bytes());
        m[9..13].copy_from_slice(&c.to_le_bytes());
        rt::sys::channel_write(rt::BOOTSTRAP, m.as_ptr(), m.len(), core::ptr::null(), 0);
    };
    let mut listener: Option<rt::net::Listener> = None;
    loop {
        let w = rt::sys::object_wait(rt::BOOTSTRAP, sig::READABLE | sig::PEER_CLOSED, u64::MAX);
        let mut m = [0u8; 8];
        let mut h = [0u64; 1];
        let r = rt::sys::channel_read(rt::BOOTSTRAP, m.as_mut_ptr(), 8, h.as_mut_ptr(), 1);
        if r.status != 0 {
            if w.a1 as u32 & sig::PEER_CLOSED != 0 {
                return 0;
            }
            continue;
        }
        match m[0] {
            b'L' if r.a2 == 1 => {
                let port = u16::from_le_bytes([m[1], m[2]]);
                listener = Some(rt::net::Listener::from_channel(h[0], port, (0, 0)));
                reply(b'L', 0, 0, 0);
            }
            b'R' => {
                let idle = u64::from(u16::from_le_bytes([m[1], m[2]]));
                let (mut count, mut sum, mut failed) = (0u32, 0u32, 0u32);
                let mut seen = [0u8; 129]; // ('B', then one bit for each number below 1024: what the diagnostic of the test reads)
                seen[0] = b'B';
                if let Some(l) = &listener {
                    while let Ok(s) = l.accept(rt::sys::clock_get() + idle) {
                        let mut id = [0u8; 4];
                        let mut got = 0;
                        while got < 4 {
                            match s.read(&mut id[got..], rt::sys::clock_get() + 10_000) {
                                Ok(n) if n > 0 => got += n,
                                _ => break,
                            }
                        }
                        if got < 4 {
                            failed += 1;
                        }
                        if got == 4 {
                            count += 1;
                            sum = sum.wrapping_add(u32::from_le_bytes(id));
                            let n = u32::from_le_bytes(id) as usize;
                            if n < 1024 {
                                seen[1 + n / 8] |= 1 << (n % 8);
                            }
                        }
                    }
                }
                let calls = listener.as_ref().map_or(0, |l| l.accept_calls());
                reply(b'R', count | failed << 16, calls as i32, sum);
                rt::sys::channel_write(
                    rt::BOOTSTRAP,
                    seen.as_ptr(),
                    seen.len(),
                    core::ptr::null(),
                    0,
                );
            }
            _ => reply(m[0], 0, -1, 0),
        }
    }
}
