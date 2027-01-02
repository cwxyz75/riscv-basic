//! What `ctest sigrestart` (SGN2) needs and C cannot do: interrupt another thread for a signal (`pthread_kill` is SGN4's), and be the server of its own
//! calls, so that a signal lands exactly between a server's read of a request and its answer. Not an interface of the library.

use core::ffi::c_int;
use core::sync::atomic::{AtomicUsize, Ordering};

use proto::net as pn;
use rt::abi::signals as sg;
use rt::sys;
use rt::tls::Tcb;

use crate::errno;

/// Send `sig` to the thread `t` and end its wait.
///
/// # Safety
/// `t` is a live, joinable thread's `pthread_t`.
#[no_mangle]
pub unsafe extern "C" fn __os_signal_thread(t: usize, sig: c_int) -> c_int {
    let t = t as *mut Tcb;
    let _entry = crate::sig::enter();
    crate::sig::send_quiet(&(*t).signal, sig);
    sys::thread_interrupt((*t).posix.handle.load(Ordering::SeqCst)).status
}

/// Make `sig` pending for the thread `t` without ending its wait: it is due with the next one that does.
///
/// # Safety
/// As [`__os_signal_thread`].
#[no_mangle]
pub unsafe extern "C" fn __os_post_thread(t: usize, sig: c_int) {
    let _entry = crate::sig::enter();
    crate::sig::send_quiet(&(*(t as *mut Tcb)).signal, sig);
}

/// Make `sig` pending for the calling thread and look at nothing: as it is after a stop that found the thread inside the library, with no look
/// left to come before the library is left.
#[no_mangle]
pub extern "C" fn __os_pend_quietly(sig: c_int) {
    crate::sig::send_quiet(crate::sig::me(), sig);
}

/// The next wait of the calling thread that sleeps first sets `*entered` and waits `ms` more, taking whatever interrupt comes meanwhile: the
/// gap between its look for signals and its sleep, as wide as a sender needs (`sig::sleep_gap`).
///
/// # Safety
/// `entered` stays writable until that wait.
#[no_mangle]
pub unsafe extern "C" fn __os_sleep_gap(entered: *mut c_int, ms: c_int) {
    crate::sig::set_sleep_gap(entered, ms as u64);
}

/// The calling thread's next wait, as it asks whether it can hear, finds an ask of the process server's to make again, as after a refusal,
/// and sets `*entered` and waits `ms` more before it makes it: after its look for signals, before its sleep.
///
/// # Safety
/// `entered` stays writable until that wait.
#[no_mangle]
pub unsafe extern "C" fn __os_word_gap(entered: *mut c_int, ms: c_int) {
    crate::sig::set_word_gap(entered, ms as u64);
}

/// `sig` is delivered to the calling thread as the library is left, and that delivery sleeps `ms` after its last look for signals, with `entered` set.
///
/// # Safety
/// `entered` stays writable until then.
#[no_mangle]
pub unsafe extern "C" fn __os_leave_gap(entered: *mut c_int, ms: c_int, sig: c_int) {
    crate::sig::leave_gap(entered, ms as u64, sig);
}

/// The thread, and the point of a delivery, that is to take a breakpoint there (0: no thread).
static TRAP_OF: AtomicUsize = AtomicUsize::new(0);
static TRAP_AT: AtomicUsize = AtomicUsize::new(0);

/// The calling thread's next pass of point `at` of a delivery (`trap_gap`'s callers) executes `ebreak`: its `SIGTRAP` handler is a
/// second signal at exactly that point. The handler that returns skips the four bytes.
#[no_mangle]
pub extern "C" fn __os_trap_gap(at: c_int) {
    TRAP_AT.store(at as usize, Ordering::SeqCst);
    TRAP_OF.store(
        core::ptr::from_ref(crate::sig::me()) as usize,
        Ordering::SeqCst,
    );
}

#[inline]
pub(crate) fn trap_gap(at: usize) {
    if TRAP_OF.load(Ordering::Relaxed) == 0 {
        return;
    }
    let me = core::ptr::from_ref(crate::sig::me()) as usize;
    if TRAP_AT.load(Ordering::SeqCst) == at
        && TRAP_OF
            .compare_exchange(me, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        // SAFETY: a breakpoint, whose handler goes on after it or elsewhere.
        unsafe { core::arch::asm!(".option push", ".option norvc", "ebreak", ".option pop") };
    }
}

static EXEC_ENTERED: AtomicUsize = AtomicUsize::new(0);
static EXEC_GO: AtomicUsize = AtomicUsize::new(0);

/// The next `exec` of the process sets `*entered` and waits for `*go` before it starts the program (and after the process server, where there is
/// one, has stopped writing to this image), for 10 s at most.
///
/// # Safety
/// Both stay valid until that `exec` has gone on.
#[no_mangle]
pub unsafe extern "C" fn __os_exec_hold(entered: *mut c_int, go: *const c_int) {
    EXEC_GO.store(go as usize, Ordering::SeqCst);
    EXEC_ENTERED.store(entered as usize, Ordering::SeqCst);
}

pub(crate) fn exec_hold() {
    let entered = EXEC_ENTERED.swap(0, Ordering::SeqCst) as *mut c_int;
    if entered.is_null() {
        return;
    }
    let go = EXEC_GO.load(Ordering::SeqCst) as *const c_int;
    // SAFETY: the hook's caller keeps both valid.
    unsafe { entered.write_volatile(1) };
    let until = sys::clock_get() + 10_000;
    let never = core::sync::atomic::AtomicU32::new(0);
    // SAFETY: as above.
    while unsafe { go.read_volatile() } == 0 {
        if sys::clock_get() >= until {
            // (said, so that a test whose hold lapsed does not pass)
            // SAFETY: as above.
            unsafe { entered.write_volatile(2) };
            return;
        }
        // (a test's hold: the word is another thread's plain store, looked at each millisecond)
        sys::futex_wait(never.as_ptr(), 0, sys::clock_get() + 1);
    }
}

/// The calling thread's effective priority, a lent one included.
#[no_mangle]
pub extern "C" fn __os_test_sched_effective() -> c_int {
    ((sys::thread_sched(0).a1 >> 16) & 0xff) as c_int
}

/// The lowest base priority of the signal thread and the watchdog (0: not running).
#[no_mangle]
pub extern "C" fn __os_test_service_prio() -> c_int {
    crate::sigthread::service_prio()
}

/// `debug_stat` `which` with `arg` for the calling thread (WN8: a `fault-alloc` kernel's controls, the program having the debug resource its parent
/// passed on). 0 where the kernel has no such selector.
#[no_mangle]
pub extern "C" fn __os_test_debug_stat(which: u64, arg: u64) -> u64 {
    sys::debug_stat2(which, arg)
}

/// DL1: of the mapping at `addr`, what it may be raised to (`*max_perms`) and how many handles of this process's table name its memory: every handle
/// value a young process can hold is asked for its koid. -1: nothing is mapped there; -2: the scan does not find a VMO it is holding.
///
/// # Safety
/// `max_perms` is writable.
#[no_mangle]
pub unsafe extern "C" fn __os_test_mapping_handles(addr: usize, max_perms: *mut u64) -> c_int {
    fn holding(koid: u64) -> c_int {
        let mut n = 0;
        // (`generation << 24 | slot + 1`)
        for generation in 0..256u64 {
            for slot in 1..=256u64 {
                if sys::handle_basic(generation << 24 | slot).is_ok_and(|b| b.koid == koid) {
                    n += 1;
                }
            }
        }
        n
    }
    let me = sys::process_self();
    if me.status != 0 {
        return -2;
    }
    let mut rec = [0u64; 8];
    let r = sys::process_map_info(me.a1 as u64, addr as u64, &mut rec);
    sys::handle_close(me.a1 as u64);
    let [base, len, _, ceiling, koid, ..] = rec;
    if r.status != 0 || len == 0 || (addr as u64) < base || koid == 0 {
        return -1;
    }
    // SAFETY: the caller's.
    unsafe { *max_perms = ceiling };
    // (the control: a VMO this process does hold is found)
    let v = sys::vmo_create(1);
    let known = v.status == 0 && sys::handle_basic(v.a1 as u64).is_ok_and(|b| holding(b.koid) == 1);
    sys::handle_close(v.a1 as u64);
    if !known {
        return -2;
    }
    holding(koid)
}

/// Whether `pc` is in the system library this process has mapped.
#[no_mangle]
pub extern "C" fn __os_test_in_library(pc: usize) -> c_int {
    let (lo, hi) = rt::library::text();
    c_int::from((lo..hi).contains(&pc))
}

/// Where the system library's code is.
#[no_mangle]
pub extern "C" fn __os_test_library() -> u64 {
    rt::library::text().0 as u64
}

/// Spin in the program's own code with `value` in a register until `*go` is not 0, as a stub does with a library address for a few
/// instructions before it calls: what the register says afterwards.
///
/// # Safety
/// `go` points at a word that another writes.
#[no_mangle]
pub unsafe extern "C" fn __os_test_hold(value: u64, go: *const c_int) -> u64 {
    let after: u64;
    // SAFETY: reads `*go` alone.
    unsafe {
        core::arch::asm!(
            "1:",
            "lw {t}, 0({go})",
            "beqz {t}, 1b",
            "# {a}",
            go = in(reg) go,
            t = out(reg) _,
            a = inout(reg) value => after,
        );
    }
    after
}

/// The places the calling thread has taken for kept calls.
#[no_mangle]
pub extern "C" fn __os_test_parked() -> c_int {
    rt::tls::current().map_or(0, |t| {
        // SAFETY: the calling thread's own block.
        unsafe { (*t.as_ptr()).signal.nparked.load(Ordering::Relaxed) as c_int }
    })
}

/// The calling thread's library depth: 0 in the program's own code.
#[no_mangle]
pub extern "C" fn __os_test_depth() -> c_int {
    rt::tls::current().map_or(0, |t| {
        // SAFETY: the calling thread's own block.
        unsafe { (*t.as_ptr()).signal.depth.load(Ordering::Relaxed) as c_int }
    })
}

/// A channel: `fds[0]` for [`__os_test_call`] and the like, `fds[1]` for the server's end.
///
/// # Safety
/// `ends` has room for two.
#[no_mangle]
pub unsafe extern "C" fn __os_test_channel(ends: *mut u64) -> c_int {
    let r = sys::channel_create();
    *ends = r.a1 as u64;
    *ends.add(1) = r.a2 as u64;
    r.status
}

fn done(r: Result<u64, rt::fs::FsError>) -> i64 {
    match r {
        Ok(a) => a as i64,
        Err(e) => {
            errno::set(crate::fd::errno_of(e.status()));
            -1
        }
    }
}

/// A file call (`SYNC`) on `ch`: the number the server answered with, or -1 and `errno`.
#[no_mangle]
pub extern "C" fn __os_test_call(ch: u64) -> i64 {
    let _entry = crate::sig::enter();
    let mut fs = rt::fs::Fs::new(ch);
    done(
        fs.call(proto::file::op::SYNC, 0, 0, 0, 0, &[], None)
            .map(|a| a.a),
    )
}

/// A `MakeRoom` on `ch`: what the server answered, or -1 and `errno`.
#[no_mangle]
pub extern "C" fn __os_test_room(ch: u64) -> i64 {
    let _entry = crate::sig::enter();
    let mut fs = rt::fs::Fs::new(ch);
    done(
        fs.call(
            proto::file::op::MAKE_ROOM,
            proto::file::room::BUDGET,
            0,
            0,
            4096,
            &[],
            None,
        )
        .map(|a| a.a),
    )
}

/// A file write (`WRITE`, the connection has no stream): the number of bytes, or -1 and `errno`.
///
/// # Safety
/// `buf` holds `len` bytes.
#[no_mangle]
pub unsafe extern "C" fn __os_test_write(ch: u64, buf: *const u8, len: usize) -> i64 {
    let _entry = crate::sig::enter();
    let mut fs = rt::fs::Fs::new(ch);
    let data = core::slice::from_raw_parts(buf, len);
    done(fs.write(0, data).map(|n| n as u64))
}

/// An `Accept` on `ch` as a listener's channel: 0, or -1 and `errno`.
#[no_mangle]
pub extern "C" fn __os_test_accept(ch: u64) -> c_int {
    let _entry = crate::sig::enter();
    let listener = rt::net::Listener::from_channel(ch, 1, (0, 0));
    let r = listener.try_accept();
    // (the channel is the program's)
    core::mem::forget(listener);
    match r {
        Ok(_) => 0,
        Err(e) => {
            errno::set(crate::socket::errno_of_net(e));
            -1
        }
    }
}

/// The server's end: wait (up to `ms`) for a request and read it. The call's reply id (0: none came), with the request's txid in `txid`.
///
/// # Safety
/// `txid` is writable.
#[no_mangle]
pub unsafe extern "C" fn __os_test_read(ch: u64, ms: u64, txid: *mut u32) -> u64 {
    let w = sys::object_wait(ch, sg::READABLE, sys::clock_get() + ms);
    if w.status != 0 {
        return 0;
    }
    let mut buf = [0u8; 4096];
    let mut handles = [0u64; 4];
    let r = sys::channel_read(
        ch,
        buf.as_mut_ptr(),
        buf.len(),
        handles.as_mut_ptr(),
        handles.len(),
    );
    if r.status != 0 {
        return 0;
    }
    for &h in handles.iter().take(r.a2) {
        sys::handle_close(h);
    }
    *txid = proto::file::peek_txid(&buf[..r.a1]).unwrap_or(0);
    r.a3 as u64
}

/// Answer a file call with the number `a` (and `a` as the count of a write).
#[no_mangle]
pub extern "C" fn __os_test_reply(ch: u64, id: u64, txid: u32, a: u64) -> c_int {
    let _entry = crate::sig::enter();
    let reply = proto::file::Reply {
        txid,
        status: 0,
        a,
        payload: &[],
    }
    .encode()
    .unwrap_or_default();
    rt::service::answer(ch, id, &reply, &[]);
    0
}

/// Say on the server's end that a connection waits (what `netd` sets on a listener's channel).
#[no_mangle]
pub extern "C" fn __os_test_waiting(server: u64) -> c_int {
    sys::object_signal_peer(server, 0, pn::LISTENER_WAITING).status
}

/// Answer an `Accept` with a connection.
#[no_mangle]
pub extern "C" fn __os_test_reply_accept(server: u64, id: u64) -> c_int {
    let _entry = crate::sig::enter();
    let Ok(body) = pn::encode_accept_reply(([127, 0, 0, 1], 1), ([127, 0, 0, 1], 2)) else {
        return -1;
    };
    let Ok(reply) = pn::encode_ep_reply(0, &body) else {
        return -1;
    };
    rt::service::answer(server, id, &reply, &[]);
    0
}

/// The thread whose next server call between a look and a sleep drops the socket held in `LINGERING`, and that socket.
static LINGER_OF: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static LINGER_ENTERED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static LINGERING: crate::sync::Mutex<Option<crate::socket::SockRef>> =
    crate::sync::Mutex::new(None);

/// The calling thread's next wait on a set drops, between its look and its sleep, the reference to the socket `fd` taken here: the last one,
/// once `fd` is closed, so that a socket with `SO_LINGER` lingers there. `*entered` is set as the drop begins.
///
/// # Safety
/// `entered` is writable until then.
#[no_mangle]
pub unsafe extern "C" fn __os_linger_in_next_look(fd: c_int, entered: *mut c_int) {
    let _entry = crate::sig::enter();
    if let Ok(Some(s)) = crate::fd::socket_of(fd) {
        *LINGERING.lock() = Some(s);
        LINGER_ENTERED.store(entered as usize, Ordering::SeqCst);
        LINGER_OF.store(
            crate::sig::me() as *const rt::tls::SignalState as usize,
            Ordering::SeqCst,
        );
    }
}

pub(crate) fn linger_now() {
    if LINGER_OF.load(Ordering::Relaxed) != crate::sig::me() as *const rt::tls::SignalState as usize
    {
        return;
    }
    LINGER_OF.store(0, Ordering::SeqCst);
    let held = LINGERING.lock().take();
    // SAFETY: the hook's caller keeps it writable.
    unsafe { (LINGER_ENTERED.load(Ordering::SeqCst) as *mut c_int).write_volatile(1) };
    drop(held);
}

/// The return addresses of a walk (`rt::trace`) from the record at `s0`, of code whose `ra` was that (0: none held), into `out`. How many.
///
/// # Safety
/// `out` has room for `max` words.
#[no_mangle]
pub unsafe extern "C" fn __os_test_walk(
    ra: usize,
    s0: usize,
    out: *mut usize,
    max: c_int,
) -> c_int {
    let mut n = 0;
    rt::trace::walk_from(ra, s0, &mut |a| {
        if n < max {
            // SAFETY: the caller's.
            unsafe { *out.add(n as usize) = a };
            n += 1;
        }
    });
    n
}

static WALK_ENTERED: AtomicUsize = AtomicUsize::new(0);
static WALK_GO: AtomicUsize = AtomicUsize::new(0);
static WALK_QUEUED: AtomicUsize = AtomicUsize::new(0);

/// The next walk (`exit`, `fflush(NULL)`) that finds a stream busy sets `*entered` and waits for `*go`, before it queues or (`queued`)
/// after it has and before it sleeps, for 10 s at most. It spins: a sleep would take the interrupt a holder sends.
///
/// # Safety
/// Both stay valid until then.
#[no_mangle]
pub unsafe extern "C" fn __os_walk_hold(entered: *mut c_int, go: *const c_int, queued: c_int) {
    WALK_QUEUED.store(queued as usize, Ordering::SeqCst);
    WALK_GO.store(go as usize, Ordering::SeqCst);
    WALK_ENTERED.store(entered as usize, Ordering::SeqCst);
}

pub(crate) fn at_walk_queue(queued: bool) {
    if WALK_QUEUED.load(Ordering::SeqCst) != usize::from(queued) {
        return;
    }
    let entered = WALK_ENTERED.swap(0, Ordering::SeqCst) as *mut c_int;
    if entered.is_null() {
        return;
    }
    let go = WALK_GO.load(Ordering::SeqCst) as *const c_int;
    // SAFETY: the hook's caller keeps both valid.
    unsafe { entered.write_volatile(1) };
    let until = sys::clock_get() + 10_000;
    // SAFETY: as above.
    while unsafe { go.read_volatile() } == 0 && sys::clock_get() < until {
        core::hint::spin_loop();
    }
}

static DRAIN_SIGNAL: AtomicUsize = AtomicUsize::new(0);

/// The next walk that was woken gets `sig` for its thread, with an interrupt, just before it takes the pending interrupt off.
#[no_mangle]
pub extern "C" fn __os_drain_signal(sig: c_int) {
    DRAIN_SIGNAL.store(sig as usize, Ordering::SeqCst);
}

pub(crate) fn at_drain() {
    let sig = DRAIN_SIGNAL.swap(0, Ordering::SeqCst) as c_int;
    if sig != 0 {
        interrupt_self(sig);
    }
}

fn interrupt_self(sig: c_int) {
    let me = crate::sig::me();
    crate::sig::send_quiet(me, sig);
    me.poke.swap(1, Ordering::SeqCst);
    sys::thread_interrupt(me.handle.load(Ordering::SeqCst));
}

/// Whether an interrupt is pending for the calling thread (it is taken).
#[no_mangle]
pub extern "C" fn __os_take_interrupt() -> c_int {
    let never = core::sync::atomic::AtomicU32::new(0);
    let r = sys::futex_wait(never.as_ptr(), 0, 1);
    c_int::from(r.status() == Some(rt::abi::status::Status::Interrupted))
}

/// How the calling thread's handlers reached it: how many run on frames the signal thread pushed (times 256) and how many the thread runs
/// itself, in a wait or on its way out of the library.
#[no_mangle]
pub extern "C" fn __os_handler_path() -> c_int {
    let (pushed, own) = crate::words::paths();
    (pushed * 256 + own) as c_int
}

/// The calling thread has left its handlers: the count of those on the signal thread's frames starts again.
#[no_mangle]
pub extern "C" fn __os_handler_path_reset() {
    crate::sig::me()
        .framed
        .store(0, core::sync::atomic::Ordering::Relaxed);
}

static HAND_OVER_OF: AtomicUsize = AtomicUsize::new(0);
static HAND_OVER_SIGNAL: AtomicUsize = AtomicUsize::new(0);

/// The calling thread's next hand-over of a priority-inheritance lock that has a sleeper finds `sig` sent to the thread and goes on as
/// after a kernel call that answered INTERRUPTED (which takes sixteen lost swaps of the word to happen for real).
#[no_mangle]
pub extern "C" fn __os_hand_over_signal(sig: c_int) {
    HAND_OVER_SIGNAL.store(sig as usize, Ordering::SeqCst);
    HAND_OVER_OF.store(crate::sig::me() as *const _ as usize, Ordering::SeqCst);
}

pub(crate) fn at_hand_over() -> bool {
    let mine = crate::sig::me() as *const _ as usize;
    let hit = HAND_OVER_OF
        .compare_exchange(mine, 0, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok();
    if hit {
        crate::sig::send_quiet(
            crate::sig::me(),
            HAND_OVER_SIGNAL.load(Ordering::SeqCst) as c_int,
        );
    }
    hit
}

/// How many modules the dynamic loader has (DL7): what a `dlopen` that failed must not have changed.
#[no_mangle]
pub extern "C" fn __os_test_dl_modules() -> c_int {
    let _entry = crate::sig::enter();
    crate::dlfcn::modules() as c_int
}
