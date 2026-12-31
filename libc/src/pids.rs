//! This process and the process server (SGN6, `pidd`): the connection the starter gave it (`Role::Process`), its PID, its parent's and its
//! process group, answered once at start and cached, and what the server is told of its signals.
//!
//! A process with no such connection (the kernel tests start programs so) has no PID but what it makes up: it reads as 1, a `fork` child is
//! numbered by its process koid, and nothing is told anyone.

use crate::sync::Mutex;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use rt::sys;

static CONN: AtomicU64 = AtomicU64::new(0);
static PID: AtomicU32 = AtomicU32::new(0);
static PPID: AtomicU32 = AtomicU32::new(0);
static PGRP: AtomicU32 = AtomicU32::new(0);
/// The caught, ignored and blocked sets the server was last told. Held while they are read from the signal table and sent, so that two
/// threads' changes arrive in the order they were made (the order is this lock, then the table's). A library lock, so no handler runs under
/// it (one that changed a disposition would wait for itself).
static TOLD: Mutex<(u64, u64, u64)> = Mutex::new((u64::MAX, u64::MAX, u64::MAX));

/// Start-up: who the server says this process is (0: there is none). The same call tells it what is so of the signal sets: this library
/// starts every program with all dispositions default and nothing blocked, whatever its starter ignored.
pub fn init(conn: u64) {
    if conn == 0 {
        return;
    }
    crate::sig::quietly(|| {
        let mut told = TOLD.lock();
        let now = crate::sig::sets();
        let Ok(h) = rt::pid::hello_with_sets(conn, now.0, now.1, now.2) else {
            return;
        };
        *told = now;
        CONN.store(conn, Ordering::Relaxed);
        PID.store(h.pid, Ordering::Relaxed);
        PPID.store(h.ppid, Ordering::Relaxed);
        PGRP.store(h.pgid, Ordering::Relaxed);
    });
    // (what was kept for this program before it started)
    crate::reactor::drain();
    crate::sig::deliver();
}

/// The connection to the server (0: none).
pub fn conn() -> u64 {
    CONN.load(Ordering::Relaxed)
}

/// This process's PID, its parent's and its group's (0: not known).
pub fn pid() -> u32 {
    PID.load(Ordering::Relaxed)
}

pub fn ppid() -> u32 {
    PPID.load(Ordering::Relaxed)
}

pub fn pgrp() -> u32 {
    PGRP.load(Ordering::Relaxed)
}

/// The server has said this process has a new parent (the old one ended).
pub fn set_ppid(p: u32) {
    PPID.store(p, Ordering::Relaxed);
}

/// The process group is `g` now.
pub fn set_pgrp(g: u32) {
    PGRP.store(g, Ordering::Relaxed);
}

/// `fork` holds what was told over the copy of the memory: the signal thread takes it. Order: before `reactor`'s `DRAIN` and `sig`'s `TABLE`.
pub(crate) fn fork_lock() -> impl Sized {
    TOLD.lock()
}

/// In a `fork` child: let go of it.
pub(crate) fn fork_child_unlock() {
    // SAFETY: the calling thread is the copy of the one that holds it (its guard is the parent's and is never dropped here).
    unsafe { TOLD.force_unlock() };
}

/// Tell the server what this process catches, ignores and blocks, if it has changed. False: it could not be told (it is at the next
/// change or `fork`).
pub fn publish() -> bool {
    let c = conn();
    // (a `vfork` child's changes are undone when it goes: they are the program's it starts, not this process's)
    if c == 0 || crate::spawn::in_vfork_child() {
        return true;
    }
    crate::sig::quietly(|| {
        let mut told = TOLD.lock();
        let now = crate::sig::sets();
        if *told == now {
            return true;
        }
        let ok = rt::pid::sets(c, now.0, now.1, now.2).is_ok();
        if ok {
            *told = now;
        }
        ok
    })
}

/// `exec`: tell the server that `mask`, the calling thread's, is blocked (it alone goes on). The next [`publish`] tells it the
/// process's again. False: it could not be told.
pub(crate) fn tell_mask(mask: u64) -> bool {
    let c = conn();
    crate::sig::quietly(|| {
        let mut told = TOLD.lock();
        let now = crate::sig::sets();
        *told = (u64::MAX, u64::MAX, u64::MAX);
        rt::pid::sets(c, now.0, now.1, (now.2 | mask) & !now.0).is_ok()
    })
}

/// [`publish`] by the signal thread: not if another thread is telling, which it would wait for. False: it has not been told.
pub fn try_publish() -> bool {
    let c = conn();
    if c == 0 {
        return true;
    }
    let Some(mut told) = TOLD.try_lock() else {
        return false;
    };
    let now = crate::sig::sets();
    if *told != now {
        if rt::pid::sets(c, now.0, now.1, now.2).is_err() {
            return false;
        }
        *told = now;
    }
    true
}

/// A `fork` child: the connection that was reserved for it in place of its parent's, which it closes (its copy), and its numbers.
pub fn fork_child(conn: u64, pid: u32, ppid: u32) {
    let old = CONN.swap(conn, Ordering::Relaxed);
    if old != 0 && old != conn {
        sys::handle_close(old);
    }
    PID.store(pid, Ordering::Relaxed);
    PPID.store(ppid, Ordering::Relaxed);
}
