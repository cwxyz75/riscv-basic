//! Blocking helpers over sockets (S4-SPEC section 9): `read`/`write_all` that wait on the
//! right signal. Stdio waits have no deadline (a slow pipe reader must not break a
//! pipeline). A write the kernel refuses for `NO_MEMORY` (the shared IPC budget) or `QUOTA` (the job's own
//! queued-data limit, OD188) fails **at once** with that error: no event says that room has come back, so
//! nothing here waits for it (OD420, CONCURRENCY rule 4). A program that wants to try again decides so.

use crate::sys;
use abi::limits::SOCKET_BUFFER;
use abi::signals;
use abi::status::Status;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoError {
    /// The other end is gone (writing), or the stream is broken.
    PeerClosed,
    /// The kernel's shared IPC budget had no room for the write.
    NoMemory,
    /// The job's own queued-data limit had no room for the write (OD188).
    Quota,
    Other(i32),
}

/// Wait for `mask` on `h`. A wait that *fails* (a handle without WAIT, a bad handle) must end
/// the operation with that error: ignoring it would turn the caller's loop into a busy spin.
fn wait(h: u64, mask: u32, deadline: u64) -> Result<(), IoError> {
    let r = sys::object_wait(h, mask, deadline);
    match r.status() {
        Some(Status::Ok) | Some(Status::TimedOut) => Ok(()),
        _ => Err(IoError::Other(r.status)),
    }
}

/// Read up to `buf.len()` bytes; `Ok(0)` is end of stream (the peer closed after the data
/// drained). Blocks until at least one byte or the end.
pub fn read(h: u64, buf: &mut [u8]) -> Result<usize, IoError> {
    if buf.is_empty() {
        return Ok(0);
    }
    loop {
        let r = sys::socket_read(h, buf.as_mut_ptr(), buf.len());
        match r.status() {
            Some(Status::Ok) => return Ok(r.a1),
            Some(Status::PeerClosed) => return Ok(0),
            // (AC6: nothing was taken: call again now)
            Some(Status::Retry) => {}
            Some(Status::ShouldWait) => wait(
                h,
                signals::READABLE | signals::PEER_CLOSED | signals::WRITE_CLOSED,
                u64::MAX,
            )?,
            _ => return Err(IoError::Other(r.status)),
        }
    }
}

/// Write all of `data`, waiting for room (the peer's WRITABLE) as needed. A write refused for memory or quota ends the call with that error.
pub fn write_all(h: u64, mut data: &[u8]) -> Result<(), IoError> {
    while !data.is_empty() {
        // The kernel refuses a single write larger than one socket buffer (TOO_BIG).
        let n = data.len().min(SOCKET_BUFFER);
        let r = sys::socket_write(h, data.as_ptr(), n);
        match r.status() {
            Some(Status::Ok) => data = &data[r.a1..],
            Some(Status::PeerClosed) => return Err(IoError::PeerClosed),
            // (AC6: nothing was written: call again now)
            Some(Status::Retry) => {}
            Some(Status::ShouldWait) => {
                wait(h, signals::WRITABLE | signals::PEER_CLOSED, u64::MAX)?
            }
            Some(Status::NoMemory) => return Err(IoError::NoMemory),
            Some(Status::Quota) => return Err(IoError::Quota),
            _ => return Err(IoError::Other(r.status)),
        }
    }
    Ok(())
}

/// Sleep about `ticks` milliseconds (a timed wait on an event nobody signals).
pub fn nap(ticks: u64) {
    let e = sys::event_create();
    if e.status == 0 {
        let h = e.a1 as u64;
        sys::object_wait(h, signals::USER_MASK, sys::clock_get() + ticks + 1); // (+1: the clock floors)
        sys::handle_close(h);
    }
}
