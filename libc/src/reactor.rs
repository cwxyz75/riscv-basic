//! What a blocking call hears beside its own objects (SGN7): what the process server writes to this process's connection (`proto::pid::push`:
//! signals, its children's ends and stops, its own parent and group), and a change that another thread made (`sigwait`'s).
//!
//! **Who reads the connection.** The signal thread when it runs (it is bound to the connection). Otherwise the thread that waits or asks:
//! a program with one thread sleeps on the connection itself and needs no port, no thread and no lock shared with anything that blocks. A
//! program with more threads and something to hear starts the signal thread, and each waiter then sleeps on a word of its own
//! (`spawn.rs`), so that an event wakes the one it is for.
//!
//! **What the server cannot write** for want of memory or quota it holds, and raises [`proto::pid::ASK`] on this end: whoever reads the
//! connection asks for it (`rt::pid::take`: the bit is cleared, then it asks), so every wait on the connection waits for the bit too. An
//! ask that is itself refused stays noted ([`refused`]): a call that waits for what the server holds answers `ENOMEM`, and the next look
//! asks again. Nothing is asked again by time.
//!
//! **No process server** (a kernel test's program): there is no connection; a child is heard of by its process handle (`spawn::scan_all`).
//!
//! **Locks.** `DRAIN` (one reader of the connection at a time, so that what it says is recorded in the order it was written). The order is
//! `DRAIN`, then `spawn`'s `CHILDREN`, then `sig`'s `VFORK_SAVED`, then `sig`'s `TABLE` (each may be taken with those before it held, none
//! with one after it). Nothing that holds `CHILDREN` or `TABLE` calls into this module, but for [`refused`], one load, and
//! [`acknowledge`], one write that waits for nothing. Nothing under `DRAIN` waits for a client or for time: the
//! calls made under it (an `ACK` whose write was refused or whose answer says what it let through has been written, and
//! `CHILDREN`'s pages) are answered at once.

use crate::sync::Mutex;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use rt::sys;

static DRAIN: Mutex<()> = Mutex::new(());
/// What is kept of asking for what the server holds.
static ASKED: rt::pid::Asked = rt::pid::Asked::new();
/// What a wait on the connection wakes for.
pub const HEARS: u32 = rt::abi::signals::READABLE | proto::pid::ASK;
/// The signals taken that the server has not been told of (it refused the write).
static UNACKED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// A count of the changes recorded (`sigwait`'s waiters sleep on it).
static CHANGES: AtomicU32 = AtomicU32::new(0);

/// `fork` holds the reader's lock over the copy of the memory: the signal thread takes it.
pub(crate) fn fork_lock() -> crate::sync::MutexGuard<'static, ()> {
    DRAIN.lock()
}

/// In a `fork` child: let go of it.
pub(crate) fn fork_child_unlock() {
    // SAFETY: the calling thread is the copy of the one that holds it (its guard is the parent's and is never dropped here).
    unsafe { DRAIN.force_unlock() };
}

/// Ask for the children an `exec`'s program is owed (`spawn::take_children`): under `DRAIN`, so that one walk is made at a time and
/// nothing is read meanwhile. On a thread of the program's only: it uses the heap. Refused, they are asked for again at the next wait.
pub fn list_children() {
    let conn = crate::pids::conn();
    if conn == 0 || !crate::spawn::children_owed() || crate::spawn::in_vfork_child() {
        return;
    }
    crate::sig::quietly(|| {
        let _one = DRAIN.lock();
        if !crate::spawn::take_children(conn) {
            crate::spawn::refused();
        }
    });
}

/// Take what the server has written: true if it wrote anything. Never blocks. (A `vfork` child leaves it: it is its parent's.)
pub fn drain() -> bool {
    let conn = crate::pids::conn();
    if conn == 0 || crate::spawn::in_vfork_child() {
        return false;
    }
    crate::sig::quietly(|| {
        let _one = DRAIN.lock();
        take_in(conn)
    })
}

/// [`drain`]'s reading and acknowledging, with `DRAIN` held.
fn take_in(conn: u64) -> bool {
    let (any, taken) = read(conn);
    // (recorded here: the server forgets them now)
    // (one the server could not be told is told with the next)
    let taken = taken | UNACKED.swap(0, Ordering::SeqCst);
    if taken != 0 && !rt::pid::ack(conn, taken) {
        UNACKED.fetch_or(taken, Ordering::SeqCst);
    }
    any
}

/// Read what the server has written, with `DRAIN` held: whether it wrote anything, and the signals to say are taken.
fn read(conn: u64) -> (bool, u64) {
    let (mut any, mut taken) = (false, 0u64);
    let was_refused = ASKED.refused();
    let asked = rt::pid::take(conn, &ASKED, &mut |p| {
        use rt::pid::Push;
        any = true;
        match p {
            Push::Signal {
                sig,
                sender,
                code,
                value,
            } => {
                if (1..=64).contains(&sig) {
                    taken |= 1 << (sig - 1);
                    let from = crate::sig::Sender {
                        pid: sender,
                        code: code as i8,
                        status: 0,
                        value,
                    };
                    crate::sig::post_from(sig as core::ffi::c_int, from);
                }
            }
            // (acknowledged when the program has taken the last of them: the server holds the next until then)
            Push::Queued {
                sig,
                sender,
                n,
                records,
                more,
            } => {
                let records = records
                    .iter()
                    .take(n as usize)
                    .map(|r| cfmt::sigrt::Record {
                        code: r.code,
                        pid: sender,
                        value: r.value,
                    });
                crate::sig::post_batch(sig.min(64) as core::ffi::c_int, records, more);
            }
            Push::Ppid(p) => crate::pids::set_ppid(p),
            Push::Pgrp(g) => crate::pids::set_pgrp(g),
            Push::Exited {
                child,
                code,
                released,
                koid,
            } => crate::spawn::child_exited(child, code, released, koid),
            Push::Stopped { child, sig, turn } => {
                crate::spawn::child_stopped(child, sig as u8, turn)
            }
            Push::Continued { child, turn } => crate::spawn::child_continued(child, turn),
            Push::Gone { child } => crate::spawn::child_gone(child),
            // (a C program starts no chain: the shell does)
            Push::ChainEnded { .. } => {}
            Push::Moved { child, pgrp } => crate::spawn::child_moved(child, pgrp),
        }
    });
    if asked.is_err() {
        crate::spawn::refused();
        // (once: a thread that looks asks again, and must not wake the others each time)
        if !was_refused {
            crate::sig::rouse();
        }
        any = true;
    }
    if any {
        changed();
    }
    (any, taken)
}

/// Say that the batches of the signals of `mask` are taken: written, or else told with the next acknowledgement the server takes
/// ([`unacked`]). It waits for nothing, so the signal table's lock may be held (and a `vfork` child says it for its parent, whose
/// queue it took from).
pub(crate) fn acknowledge(mask: u64) {
    let conn = crate::pids::conn();
    if conn != 0 && !rt::pid::try_ack(conn, mask) {
        UNACKED.fetch_or(mask, Ordering::SeqCst);
    }
}

/// The signals of which the server may hold more behind a batch that has been taken whole, and those being asked for now.
static EXPECTING: AtomicU64 = AtomicU64::new(0);
static ASKING: AtomicU64 = AtomicU64::new(0);

/// A batch of `sig`'s bit has been taken whole: there may be more.
pub(crate) fn expect(bit: u64) {
    EXPECTING.fetch_or(bit, Ordering::SeqCst);
}

/// A batch of `sig`'s bit has arrived.
pub(crate) fn arrived(bit: u64) {
    EXPECTING.fetch_and(!bit, Ordering::SeqCst);
    // (it was heard that the last was taken: saying so again would take this one)
    UNACKED.fetch_and(!bit, Ordering::SeqCst);
}

/// The server may hold more of a signal whose batch is taken: it is asked for, and has arrived when this returns, so that the
/// signal chosen next is the lowest of all that are pending. Not with the table's lock held.
pub(crate) fn catch_up() {
    if EXPECTING.load(Ordering::SeqCst) | ASKING.load(Ordering::SeqCst) == 0 {
        return;
    }
    ask(false);
}

/// What the server writes once it has done with what was written to it is here when this returns.
pub(crate) fn settle() {
    ask(true);
}

/// Under `DRAIN`, so that no handler runs on this thread meanwhile (one would be run, and not counted, inside the call) and
/// another thread that would choose a signal waits for the answer.
fn ask(always: bool) {
    let conn = crate::pids::conn();
    if conn == 0 || crate::spawn::in_vfork_child() {
        return;
    }
    crate::sig::quietly(|| {
        let _one = DRAIN.lock();
        // (`ASKING` is set before `EXPECTING` is cleared: who sees neither has nothing to wait for)
        ASKING.store(EXPECTING.load(Ordering::SeqCst), Ordering::SeqCst);
        let was = EXPECTING.swap(0, Ordering::SeqCst);
        ASKING.fetch_or(was, Ordering::SeqCst);
        if was != 0 || always {
            // (read first: a batch already here clears what need not be said of it, and said again it would take that one.
            // Only read: an acknowledgement written now could be noted as unheard and then said twice)
            let mine = if UNACKED.load(Ordering::SeqCst) != 0 {
                read(conn).1
            } else {
                0
            };
            // (with what the server could not be told, or it sends nothing more of those)
            let taken = mine | UNACKED.swap(0, Ordering::SeqCst);
            if !rt::pid::sync(conn, taken) {
                UNACKED.fetch_or(taken, Ordering::SeqCst);
                EXPECTING.fetch_or(was, Ordering::SeqCst);
            }
            // (refused or not: what is already written is taken in)
            take_in(conn);
        }
        ASKING.store(0, Ordering::SeqCst);
    })
}

/// Whether an ask is refused and not yet made good: a wait for what the server holds calls [`check`], which asks again, and if it is still
/// so answers `ENOMEM`.
pub fn refused() -> bool {
    ASKED.refused()
}

/// A test's hook: the next [`check`] finds an ask to make again, as after a refusal.
pub(crate) fn pretend_refused() {
    ASKED.pretend_refused();
}

/// Whether the server still has to be told that signals were taken (it refused to be).
pub fn unacked() -> bool {
    UNACKED.load(Ordering::SeqCst) != 0
}

/// A look for signals: with no process server, at the children (only with a handler of `SIGCHLD` to run).
pub fn look() {
    if crate::pids::conn() == 0 {
        crate::spawn::scan_if_caught();
    }
}

/// What there is to hear, for a call that asks: unless the signal thread hears it. With no process server, the children are looked at.
pub fn check() {
    crate::ptimer::catch_up();
    // (a signal the server was not told is taken is not sent again until it is: told now, whoever reads the connection)
    // (and an ask that was refused is made again at any look, the signal thread's to read or not: no bit says so)
    if UNACKED.load(Ordering::SeqCst) != 0 || ASKED.refused() {
        drain();
    }
    if crate::pids::conn() == 0 {
        // (with a handler or without: a `SIGCHLD` that is blocked must be seen pending)
        if !crate::spawn::in_vfork_child() {
            crate::spawn::scan_all();
        }
    } else if !crate::sigthread::running() {
        drain();
    }
}

/// The word that counts the changes, and its value now (read before looking at what a change would alter, then given to [`sleep`]).
pub fn changes() -> (&'static AtomicU32, u32) {
    (&CHANGES, CHANGES.load(Ordering::SeqCst))
}

/// The `sigwait`s that sleep on a port and hear the changes by the [`bell`]: with no signal thread they sleep on the server's connection (or with no
/// server, on the children), where the futex on [`CHANGES`] does not reach them.
static DEAF: AtomicU32 = AtomicU32::new(0);

/// Tell the threads that wait for a change (`sigwait`): after it is recorded.
pub fn changed() {
    CHANGES.fetch_add(1, Ordering::SeqCst);
    sys::futex_wake(CHANGES.as_ptr(), u32::MAX);
    // (both `SeqCst`, as the sleeper's count and read are: it sees the change, or it is counted here and the bell rings)
    if DEAF.load(Ordering::SeqCst) != 0 {
        ring();
    }
}

/// Count the calling thread among [`changed`]'s ringers' listeners, until [`deaf_end`]: before it binds the [`bell`] and reads the word.
pub(crate) fn deaf_begin() {
    DEAF.fetch_add(1, Ordering::SeqCst);
}

pub(crate) fn deaf_end() {
    DEAF.fetch_sub(1, Ordering::SeqCst);
}

/// Whether the calling thread sleeps on the connection itself, to read it: nothing else does. A program with threads starts the signal
/// thread for it (refused: the thread sleeps on the connection all the same, and reads what wakes it).
pub fn reads_here() -> bool {
    if crate::pids::conn() == 0 || crate::sigthread::running() {
        return false;
    }
    crate::thread::single_threaded() || crate::sigthread::need(false).is_err()
}

/// Sleep until `word` is no longer `seen`, or `until`; the thread may be woken for anything, and looks again.
pub fn sleep(word: &AtomicU32, seen: u32, until: u64) {
    if reads_here() {
        sys::object_wait_c(crate::sig::poke(), crate::pids::conn(), HEARS, until);
        drain();
    } else {
        sys::futex_wait_c(crate::sig::poke(), word.as_ptr(), seen, until, 0, 0);
    }
}

/// The event that says what a set's port binds has changed (a child was started): each set of a process with
/// threads binds it, edge-triggered. 0: not made.
static BELL_EVENT: AtomicU64 = AtomicU64::new(0);
pub const BELL: u32 = 1 << 24; // (a user bit of the event)

/// The bell, made at the first asking (no lock: two that ask at once keep one).
pub fn bell() -> Option<u64> {
    let h = BELL_EVENT.load(Ordering::SeqCst);
    if h != 0 {
        return Some(h);
    }
    let e = sys::event_create();
    if e.status != 0 {
        return None;
    }
    match BELL_EVENT.compare_exchange(0, e.a1 as u64, Ordering::SeqCst, Ordering::SeqCst) {
        Ok(_) => Some(e.a1 as u64),
        Err(theirs) => {
            sys::handle_close(e.a1 as u64);
            Some(theirs)
        }
    }
}

/// Ring it: after the change is stored (`SeqCst`, as the bell's maker reads it after), so that a sleeper either sees the change
/// or is woken.
pub fn ring() {
    let h = BELL_EVENT.load(Ordering::SeqCst);
    if h != 0 {
        // (an edge binding hears every `object_signal`, whether the bit was up or not)
        sys::object_signal(h, 0, BELL);
    }
}

/// In a `fork` child: the copied handles are closed; it makes its own.
pub fn fork_child() {
    UNACKED.store(0, Ordering::SeqCst);
    EXPECTING.store(0, Ordering::SeqCst);
    ASKING.store(0, Ordering::SeqCst);
    ASKED.reset();
    DEAF.store(0, Ordering::SeqCst);
    let bell = BELL_EVENT.swap(0, Ordering::SeqCst);
    if bell != 0 {
        sys::handle_close(bell);
    }
}

/// The system calls the process has made since the first time this was asked (LSC5's acceptance check counts those of a read).
#[no_mangle]
pub extern "C" fn __os_syscall_count() -> u64 {
    rt::count_syscalls()
}
