//! The client of `/svc/random` (S9 step 5): `fill` bytes from the system's generator.
extern crate alloc;

use crate::fs::Fs;
use crate::sys;
use abi::signals;
use abi::status::Status;
use alloc::vec::Vec;
use proto::random as pr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RandomError {
    Sys(i32),
    /// The generator **cannot** be seeded (no entropy device, or it failed to answer): there are no bytes to give, none are made up, and none will come
    /// (NR13: a waiting read gets this only then; the C library's `EIO`).
    NotSeeded,
    /// A read that does not wait (`fill_nowait`) found the generator not seeded yet: ask again later (the C library's `EAGAIN`).
    Seeding,
    /// The wait was interrupted (a signal): the C library's `EINTR`.
    Interrupted,
    TimedOut,
    Closed,
    Garbled,
}

pub struct Random {
    ch: u64,
    txid: u32,
}

impl Random {
    /// Open `random` in `svc` (a view or the registry root): one open, which returns at once. A service that has not published the name yet, or is
    /// restarting, holds the open in the registry (OD420): the first call on the connection is answered when it is there, under that call's own
    /// deadline. The error is whatever the registry said (no `random` in the view is NOT_FOUND), and is not a reason to try again.
    pub fn connect(svc: &mut Fs) -> Result<Random, RandomError> {
        match svc.open(b"random", 0, proto::file::rights::READ) {
            Ok(f) => Ok(Random { ch: f.ch, txid: 0 }),
            Err(e) => Err(RandomError::Sys(e.status())),
        }
    }

    pub fn new(ch: u64) -> Random {
        Random { ch, txid: 0 }
    }

    /// Give up the channel, open: for a server that talks to the service with a `pipeline::Backend` of its own.
    pub fn into_channel(self) -> u64 {
        core::mem::ManuallyDrop::new(self).ch
    }

    /// Fill `out` (any length) with random bytes, until `deadline` (an absolute tick; `u64::MAX`: no deadline). A generator that is not seeded yet answers
    /// when it is (NR13), so this waits for the seed; `NotSeeded` is the answer only when it can never be.
    pub fn fill(&mut self, out: &mut [u8], deadline: u64) -> Result<(), RandomError> {
        self.fill_with(out, deadline, true)
    }

    /// [`Random::fill`] that does not wait for the seed: `Seeding` at once when the generator has none yet.
    pub fn fill_nowait(&mut self, out: &mut [u8], deadline: u64) -> Result<(), RandomError> {
        self.fill_with(out, deadline, false)
    }

    fn fill_with(&mut self, out: &mut [u8], deadline: u64, wait: bool) -> Result<(), RandomError> {
        for chunk in out.chunks_mut(pr::MAX_READ) {
            self.txid = self.txid.wrapping_add(1);
            let req = if wait {
                pr::encode_read(self.txid, chunk.len() as u16)
            } else {
                pr::encode_read_nowait(self.txid, chunk.len() as u16)
            };
            let w = sys::channel_write(self.ch, req.as_ptr(), req.len(), core::ptr::null(), 0);
            if w.status != 0 {
                return Err(if w.status == Status::PeerClosed.code() {
                    RandomError::Closed
                } else {
                    RandomError::Sys(w.status)
                });
            }
            let mut buf: Vec<u8> = alloc::vec![0u8; 8 + pr::MAX_READ];
            loop {
                let wait =
                    sys::object_wait(self.ch, signals::READABLE | signals::PEER_CLOSED, deadline);
                if wait.status == Status::Interrupted.code() {
                    return Err(RandomError::Interrupted);
                }
                if wait.status != 0 {
                    return Err(RandomError::TimedOut);
                }
                let rd = sys::channel_read(
                    self.ch,
                    buf.as_mut_ptr(),
                    buf.len(),
                    core::ptr::null_mut(),
                    0,
                );
                if rd.status == Status::Retry.code() {
                    continue; // (AC6: a page a pager owed arrived; nothing was taken: read again)
                }
                if rd.status == Status::ShouldWait.code() {
                    if wait.a1 as u32 & signals::PEER_CLOSED != 0 {
                        return Err(RandomError::Closed);
                    }
                    continue;
                }
                if rd.status != 0 {
                    return Err(RandomError::Closed);
                }
                let Some((t, st, body)) = pr::decode_reply(&buf[..rd.a1]) else {
                    return Err(RandomError::Garbled);
                };
                if t != self.txid {
                    continue;
                }
                match st {
                    pr::status::OK if body.len() == chunk.len() => {
                        chunk.copy_from_slice(body);
                        break;
                    }
                    pr::status::NOT_SEEDED => return Err(RandomError::NotSeeded),
                    pr::status::SEEDING => return Err(RandomError::Seeding),
                    pr::status::NO_MEMORY => {
                        return Err(RandomError::Sys(Status::NoMemory.code()));
                    }
                    _ => return Err(RandomError::Garbled),
                }
            }
        }
        Ok(())
    }
}

impl Drop for Random {
    fn drop(&mut self) {
        sys::handle_close(self.ch);
    }
}
