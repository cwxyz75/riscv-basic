//! `SO_PEERCRED` and `SCM_CREDENTIALS` (SGN7, SKT8 item 7). The kernel does not vouch for a sender, so the process server does: the one to be named
//! gets a one-use **ticket** from its own connection (`TICKET`) and gives it to the other side, which asks who got it (`WHO`) when it first wants
//! to know. A stream's or sequenced-packet's `connect` sends its ticket in the hello. **A connector's peer is the listener**, as on Linux,
//! from `connect` on: `listen` registers the channel end it listens on (`LISTEN`), and `connect` asks who registered the peer of the end it
//! writes to (`LISTENER`). The uid and gid are the session's (the asker's own) and are **not authority**.

use crate::pids;

/// Who is at the other end of a socket.
pub(crate) enum Cred {
    /// Nobody known: not connected, or the other side had no process server, or the socket came from another process.
    Unknown,
    /// This process's number.
    Known(u32),
    /// The other side's ticket, not asked about yet, and the koid of the end it arrived at.
    Ticket(u64, u64),
}

impl Drop for Cred {
    fn drop(&mut self) {
        if let Cred::Ticket(h, _) = *self {
            rt::sys::handle_close(h);
        }
    }
}

impl Cred {
    /// The other side's PID, 0 when it is not known (yet).
    pub(crate) fn pid(&mut self) -> u32 {
        if let Cred::Ticket(t, at) = *self {
            // (`WHO` consumes the ticket: it is no longer this value's to close)
            core::mem::forget(core::mem::replace(self, Cred::Unknown));
            let pid = who(t, at);
            if pid != 0 {
                *self = Cred::Known(pid);
            }
        }
        match *self {
            Cred::Known(p) => p,
            _ => 0,
        }
    }
}

/// The koid of `end` (0: not to be had).
pub(crate) fn koid(end: u64) -> u64 {
    let r = rt::sys::koids(end);
    if r.status == 0 {
        r.a1 as u64
    } else {
        0
    }
}

/// A ticket that names this process to who receives it at the other end of `to`; none where there is no process server.
pub(crate) fn ticket(to: u64) -> Option<u64> {
    let r = rt::sys::koids(to);
    match pids::conn() {
        pidd if pidd != 0 && r.status == 0 => rt::pid::ticket(pidd, r.a2 as u64).ok(),
        _ => None,
    }
}

/// The calling process listens on the end `rx`: the handle to keep while it does (0: there is no process server). An error: the server
/// could not be told.
pub(crate) fn listening(rx: u64) -> Result<u64, i32> {
    match pids::conn() {
        0 => Ok(0),
        pidd => rt::pid::listen(pidd, rx),
    }
}

/// Who listens at the other end of `to` (0: not known).
pub(crate) fn listener(to: u64) -> u32 {
    let r = rt::sys::koids(to);
    match pids::conn() {
        pidd if pidd != 0 && r.status == 0 => rt::pid::listener(pidd, r.a2 as u64).unwrap_or(0),
        _ => 0,
    }
}

/// Who got the ticket `t`, which is consumed and arrived at the end of koid `at`; 0 when the server does not say.
pub(crate) fn who(t: u64, at: u64) -> u32 {
    match pids::conn() {
        0 => {
            rt::sys::handle_close(t);
            0
        }
        pidd => rt::pid::who(pidd, t, at).unwrap_or(0),
    }
}

/// The `struct ucred` of `pid`: `{pid, uid, gid}`, with Linux's answer (0, -1, -1) for a peer not known.
pub(crate) fn ucred(pid: u32) -> [u32; 3] {
    if pid == 0 {
        return [0, u32::MAX, u32::MAX];
    }
    // (one session, one user: the peer's are the asker's)
    // SAFETY: neither takes a pointer.
    let (uid, gid) = unsafe { (crate::compat::getuid(), crate::compat::getgid()) };
    [pid, uid, gid]
}
