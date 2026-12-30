//! The client of `/svc/clock` (FS-SPEC section 7): the wall time in UTC nanoseconds and how far to trust it.
use crate::fs::Fs;
use crate::sys;
use abi::signals;
use abi::status::Status;
use proto::clock as pc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockError {
    Sys(i32),
    TimedOut,
    Closed,
    Garbled,
}

/// What the service says the time is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    pub nanos: u64,
    /// One of `proto::clock::quality`.
    pub quality: u8,
}

pub struct Clock {
    ch: u64,
    txid: u32,
}

impl Clock {
    /// Open `clock` in `svc` (a view or the registry root): one open, which returns at once. A service that has not published the name yet, or is
    /// restarting, holds the open in the registry (OD420): the first call on the connection is answered when it is there, under that call's own
    /// deadline. The error is whatever the registry said (no `clock` in the view is NOT_FOUND), and is not a reason to try again.
    pub fn connect(svc: &mut Fs) -> Result<Clock, ClockError> {
        match svc.open(b"clock", 0, proto::file::rights::READ) {
            Ok(f) => Ok(Clock { ch: f.ch, txid: 0 }),
            Err(e) => Err(ClockError::Sys(e.status())),
        }
    }

    /// The channel (for a test that sends a malformed request).
    pub fn channel(&self) -> u64 {
        self.ch
    }

    pub fn new(ch: u64) -> Clock {
        Clock { ch, txid: 0 }
    }

    /// [`Clock::connect`] with the right to set the clock: refused by the registry for a view without WRITE.
    pub fn connect_to_set(svc: &mut Fs) -> Result<Clock, ClockError> {
        use proto::file::rights::{READ, WRITE};
        // (no wait for a name that is not there: nothing restarts the service, and a set must end)
        match svc.open_plain(b"clock", 0, READ | WRITE) {
            Ok(f) => Ok(Clock { ch: f.ch, txid: 0 }),
            Err(e) => Err(ClockError::Sys(e.status())),
        }
    }

    /// Give up the channel, open: for a server that talks to the service with a `pipeline::Backend` of its own.
    pub fn into_channel(self) -> u64 {
        core::mem::ManuallyDrop::new(self).ch
    }

    /// Set the clock, until `deadline`. `Ok(false)`: this connection may not.
    pub fn set(&mut self, nanos: u64, deadline: u64) -> Result<bool, ClockError> {
        self.txid = self.txid.wrapping_add(1);
        let req = pc::set_bytes(self.txid, nanos);
        match self.call(&req, deadline)? {
            (pc::status::OK, ..) => Ok(true),
            (pc::status::DENIED, ..) => Ok(false),
            (st, ..) if st < 0 => Err(ClockError::Sys(st)),
            _ => Err(ClockError::Garbled),
        }
    }

    /// Ask for the time, until `deadline` (an absolute tick).
    pub fn now(&mut self, deadline: u64) -> Result<Now, ClockError> {
        self.txid = self.txid.wrapping_add(1);
        let Ok(req) = pc::encode_now(self.txid) else {
            return Err(ClockError::Sys(Status::NoMemory.code()));
        };
        match self.call(&req, deadline)? {
            (pc::status::OK, nanos, quality) => Ok(Now { nanos, quality }),
            // (a refusal of the runtime for quota or memory: the kernel's status, in a header-only reply)
            (st, ..) if st < 0 => Err(ClockError::Sys(st)),
            _ => Err(ClockError::Garbled),
        }
    }

    fn call(&mut self, req: &[u8], deadline: u64) -> Result<(i32, u64, u8), ClockError> {
        let w = sys::channel_write(self.ch, req.as_ptr(), req.len(), core::ptr::null(), 0);
        if w.status != 0 {
            return Err(if w.status == Status::PeerClosed.code() {
                ClockError::Closed
            } else {
                ClockError::Sys(w.status)
            });
        }
        loop {
            let wait =
                sys::object_wait(self.ch, signals::READABLE | signals::PEER_CLOSED, deadline);
            // (the request has left: an interrupt of the thread does not take the reply from it)
            if wait.status == Status::Interrupted.code() {
                continue;
            }
            if wait.status != 0 {
                return Err(ClockError::TimedOut);
            }
            let mut buf = [0u8; pc::REPLY_LEN];
            let rd = sys::channel_read(
                self.ch,
                buf.as_mut_ptr(),
                buf.len(),
                core::ptr::null_mut(),
                0,
            );
            if rd.status == Status::ShouldWait.code() {
                if wait.a1 as u32 & signals::PEER_CLOSED != 0 {
                    return Err(ClockError::Closed);
                }
                continue;
            }
            if rd.status != 0 {
                return Err(ClockError::Closed);
            }
            let Some((t, st, nanos, quality)) = pc::decode_reply(&buf[..rd.a1]) else {
                return Err(ClockError::Garbled);
            };
            if t != self.txid {
                continue;
            }
            return Ok((st, nanos, quality));
        }
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        sys::handle_close(self.ch);
    }
}
