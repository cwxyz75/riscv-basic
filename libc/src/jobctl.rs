//! Job control on the terminal (SGN11; USER-VIEW-SPEC 9 as amended): before a read of the terminal, and a write under `TOSTOP`, this library
//! compares its process's group with the foreground group in the terminal's page (`proto::pid::ttypage`, written by the process server,
//! mapped on first use and read-only). From the background it asks the server, which sends the group SIGTTIN (SIGTTOU) as POSIX says, or
//! refuses (`EIO`: the signal ignored or blocked on a read, or an orphaned group), and the call goes on once the group does.
//!
//! **This is an agreement, not a lock**, as job control is: the terminal is a socket the program holds, and a program that does not use this
//! library, or calls the kernel itself, reads it from the background.
//!
//! A reader asleep on the terminal when its group loses it is woken by the generation bit the console server mirrors onto the socket
//! (`proto::pid::ttygen`), and looks again.

use core::ffi::c_int;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use proto::pid::{status, ttygen, ttypage};
use rt::sys;

/// Where the page is mapped (0: not yet).
static PAGE: AtomicU64 = AtomicU64::new(0);

const SIGTTIN: u32 = 21;
const SIGTTOU: u32 = 22;
const EINTR: c_int = 4;
const EIO: c_int = 5;
const ENOMEM: c_int = 12;

/// The page's address, mapping it now if it is not yet. `None`: there is none to be had (no process server, or no controlling terminal):
/// nothing is checked.
fn page() -> Option<u64> {
    let at = PAGE.load(Ordering::Acquire);
    if at != 0 {
        return Some(at);
    }
    let conn = crate::pids::conn();
    // (a `vfork` child's mappings are its parent's: it reads nothing before its `exec`)
    if conn == 0 || crate::spawn::in_vfork_child() {
        return None;
    }
    let vmo = crate::sig::quietly(|| rt::pid::ttypage(conn)).ok()?;
    let me = crate::compat::my_process();
    let at = me.and_then(|me| {
        let r = sys::process_map(me, vmo, 0, 0, 4096, 1 | rt::abi::map_flags::ANYWHERE);
        (r.status == 0).then_some(r.a1 as u64)
    });
    sys::handle_close(vmo);
    let at = at?;
    // (two threads that mapped it at once: one mapping is kept)
    match PAGE.compare_exchange(0, at, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => Some(at),
        Err(first) => {
            if let Some(me) = me {
                sys::process_unmap_range(me, at, 4096);
            }
            Some(first)
        }
    }
}

fn word(page: u64, at: usize) -> u32 {
    // SAFETY: `page` is the page `page()` mapped, readable for the life of the process, and `at` is one of `ttypage`'s aligned offsets;
    // the process server writes it from another address space, so it is read as an atomic.
    unsafe { AtomicU32::from_ptr((page as *mut u8).add(at) as *mut u32) }.load(Ordering::Acquire)
}

/// Whether the terminal's `TOSTOP` is set.
pub(crate) fn tostop() -> bool {
    page().is_some_and(|p| word(p, ttypage::TOSTOP) != 0)
}

/// Set the terminal's `TOSTOP`; `Err(errno)`.
pub(crate) fn set_tostop(on: bool) -> Result<(), c_int> {
    let conn = crate::pids::conn();
    if conn == 0 || on == tostop() {
        return Ok(());
    }
    match crate::sig::quietly(|| rt::pid::tostop(conn, on)) {
        Ok(()) | Err(status::NO_TERMINAL) => Ok(()),
        Err(status::NO_MEMORY) => Err(ENOMEM),
        Err(_) => Err(EIO),
    }
}

/// May this process read (or `write`) the terminal whose socket is `h`? `Ok(wake)`: yes; a read that then sleeps on the socket waits for the
/// bits of `wake` as well, and asks again. `Err(errno)`: `EIO`, or `EINTR` where a handler ran without `SA_RESTART`.
pub(crate) fn check(h: u64, write: bool) -> Result<u32, c_int> {
    let Some(p) = page() else {
        return Ok(0);
    };
    loop {
        // (the bits before the count, the count before the group: a change between any two of these leaves a bit the wait is not told to
        // pass over, or a group that says to ask)
        let seen = sys::object_signals(h).a1 as u32 & ttygen::ALL;
        let wake = ttygen::wake(word(p, ttypage::GEN), seen);
        // (a group another process gave this one is heard before the two are compared: a stale group must not pass for the foreground)
        crate::reactor::check();
        if word(p, ttypage::FG) == crate::pids::pgrp() || (write && word(p, ttypage::TOSTOP) == 0) {
            return Ok(wake);
        }
        let sig = if write { SIGTTOU } else { SIGTTIN };
        // (the server must know what this process does with the signal as it is now)
        crate::pids::publish();
        let blocked = crate::sig::thread_blocks(sig);
        match rt::pid::ttycheck(crate::pids::conn(), write, blocked) {
            Ok(()) => return Ok(wake),
            Err(status::BACKGROUND) => {
                crate::reactor::drain();
                let done = crate::sig::deliver();
                if done.ran && !done.restart {
                    return Err(EINTR);
                }
            }
            Err(status::ORPHANED) => return Err(EIO),
            Err(status::NO_MEMORY) => return Err(ENOMEM),
            // (not this process's controlling terminal: a session of its own since the page was mapped)
            Err(_) => return Ok(wake),
        }
    }
}
