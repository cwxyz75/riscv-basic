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
use rt::abi::status::Status;
use rt::sys;

/// Where the page is mapped (0: not yet; [`NONE`]: there is no controlling terminal, and a program gets none later).
static PAGE: AtomicU64 = AtomicU64::new(0);
const NONE: u64 = u64::MAX;

const SIGTTIN: u32 = 21;
const SIGTTOU: u32 = 22;
const EINTR: c_int = 4;
const EIO: c_int = 5;
const ENOMEM: c_int = 12;

/// The terminal's page, as this process has it.
enum Page {
    At(u64),
    /// No process server, or no controlling terminal: nothing is checked.
    Absent,
    /// It could not be had, for want of memory: the server is asked instead.
    Unmapped,
}

/// The page, mapping it now if it is not yet.
fn page() -> Page {
    match PAGE.load(Ordering::Acquire) {
        0 => {}
        NONE => return Page::Absent,
        at => return Page::At(at),
    }
    let conn = crate::pids::conn();
    // (a `vfork` child's mappings are its parent's: it reads nothing before its `exec`)
    if conn == 0 || crate::spawn::in_vfork_child() {
        return Page::Absent;
    }
    let vmo = match crate::sig::quietly(|| rt::pid::ttypage(conn)) {
        Ok(vmo) => vmo,
        Err(status::NO_TERMINAL) => {
            PAGE.store(NONE, Ordering::Release);
            return Page::Absent;
        }
        Err(_) => return Page::Unmapped,
    };
    let me = crate::compat::my_process();
    let at = me.and_then(|me| {
        let r = sys::process_map(me, vmo, 0, 0, 4096, 1 | rt::abi::map_flags::ANYWHERE);
        (r.status == 0).then_some(r.a1 as u64)
    });
    sys::handle_close(vmo);
    let Some(at) = at else {
        return Page::Unmapped;
    };
    // (two threads that mapped it at once: one mapping is kept)
    match PAGE.compare_exchange(0, at, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => Page::At(at),
        Err(first) => {
            if let Some(me) = me {
                sys::process_unmap_range(me, at, 4096);
            }
            Page::At(first)
        }
    }
}

/// A refusal for want of room: the server's, or the kernel's of the call itself.
fn no_room(e: i32) -> bool {
    e == status::NO_MEMORY || e == Status::NoMemory.code() || e == Status::Quota.code()
}

fn word(page: u64, at: usize) -> u32 {
    // SAFETY: `page` is the page `page()` mapped, readable for the life of the process, and `at` is one of `ttypage`'s aligned offsets;
    // the process server writes it from another address space, so it is read as an atomic.
    unsafe { AtomicU32::from_ptr((page as *mut u8).add(at) as *mut u32) }.load(Ordering::Acquire)
}

/// Whether the terminal's `TOSTOP` is set.
pub(crate) fn tostop() -> Result<bool, c_int> {
    match page() {
        Page::At(p) => Ok(word(p, ttypage::TOSTOP) != 0),
        Page::Absent => Ok(false),
        Page::Unmapped => Err(ENOMEM),
    }
}

/// Set the terminal's `TOSTOP`; `Err(errno)`.
pub(crate) fn set_tostop(on: bool) -> Result<(), c_int> {
    let conn = crate::pids::conn();
    // (with no page to compare with, the server is told either way)
    if conn == 0 || tostop() == Ok(on) {
        return Ok(());
    }
    match crate::sig::quietly(|| rt::pid::tostop(conn, on)) {
        Ok(()) | Err(status::NO_TERMINAL) => Ok(()),
        Err(e) if no_room(e) => Err(ENOMEM),
        Err(_) => Err(EIO),
    }
}

/// May this process read (or `write`) the terminal whose socket is `h`? `Ok(wake)`: yes; a read that then sleeps on the socket waits for the
/// bits of `wake` as well, and asks again. `Err(errno)`: `EIO`, or `EINTR` where a handler ran without `SA_RESTART`.
pub(crate) fn check(h: u64, write: bool) -> Result<u32, c_int> {
    let p = match page() {
        Page::At(p) => Some(p),
        Page::Absent => return Ok(0),
        Page::Unmapped => None,
    };
    loop {
        // (the bits before the group: a change after this look shows as bits that were not up, or as a group that says to ask)
        let wake = ttygen::wake(sys::object_signals(h).a1 as u32 & ttygen::ALL);
        // (a group another process gave this one is heard before the two are compared: a stale group must not pass for the foreground)
        crate::reactor::check();
        if p.is_some_and(|p| {
            word(p, ttypage::FG) == crate::pids::pgrp() || (write && word(p, ttypage::TOSTOP) == 0)
        }) {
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
                // (the signal could not be had for want of memory: asking again would only spin)
                if crate::reactor::refused() {
                    return Err(ENOMEM);
                }
                let done = crate::sig::deliver();
                // (with a lock of the library's held, as in `fflush(NULL)`, no handler runs: it does as this entry is left)
                if done.ran && (!done.restart || crate::sig::lock_held()) {
                    return Err(EINTR);
                }
            }
            Err(status::ORPHANED) => return Err(EIO),
            Err(e) if no_room(e) => return Err(ENOMEM),
            // (not this process's controlling terminal: a session of its own since the page was mapped)
            Err(_) => return Ok(wake),
        }
    }
}
