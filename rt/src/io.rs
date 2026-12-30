//! Blocking helpers over sockets (S4-SPEC section 9): `read`/`write_all` that wait on the
//! right signal. Stdio waits have no deadline (a slow pipe reader must not break a
//! pipeline). A write the kernel refuses for `NO_MEMORY` (the heap has no room for a page) fails **at once** with that error: no event says that
//! room has come back, so nothing here waits for it (OD420, CONCURRENCY rule 4). A program that wants to try again decides so. A socket write is
//! never refused for `QUOTA` (IPK2, SKT4): the pages are the maker's kernel bytes, and the end that has none left still takes `PIPE_BUF`.

use crate::sys;
use abi::limits::SOCKET_IO_MAX;
use abi::signals;
use abi::status::Status;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoError {
    /// The other end is gone (writing), or the stream is broken.
    PeerClosed,
    /// The kernel had no room for the write.
    NoMemory,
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
/// drained). Blocks until at least one byte or the end. A call that fails is `Err(IoError::Other)`, apart from the end of the stream; it is never
/// NO_MEMORY (WN5).
pub fn read(h: u64, buf: &mut [u8]) -> Result<usize, IoError> {
    if buf.is_empty() {
        return Ok(0);
    }
    loop {
        let r = sys::socket_read(h, buf.as_mut_ptr(), buf.len());
        match r.status() {
            Some(Status::Ok) => return Ok(r.a1),
            Some(Status::PeerClosed) => return Ok(0),
            Some(Status::ShouldWait) => wait(
                h,
                signals::READABLE | signals::PEER_CLOSED | signals::WRITE_CLOSED,
                u64::MAX,
            )?,
            _ => return Err(IoError::Other(r.status)),
        }
    }
}

/// Write all of `data`, waiting for room (the peer's WRITABLE) as needed. A write refused for memory or for the maker's limit while the reader holds unread bytes is SHOULD_WAIT (NR14), so it waits for the reader's read; with nothing unread the refusal ends the call with that error.
pub fn write_all(h: u64, mut data: &[u8]) -> Result<(), IoError> {
    while !data.is_empty() {
        // The kernel refuses a single write larger than one socket buffer (TOO_BIG).
        let n = data.len().min(SOCKET_IO_MAX);
        let r = sys::socket_write(h, data.as_ptr(), n);
        match r.status() {
            Some(Status::Ok) => data = &data[r.a1..],
            Some(Status::PeerClosed) => return Err(IoError::PeerClosed),
            Some(Status::ShouldWait) => {
                // (WRITE_SHUT: the end's write side is shut, and the room never comes: the next write says BAD_STATE)
                wait(
                    h,
                    signals::WRITABLE | signals::PEER_CLOSED | signals::WRITE_SHUT,
                    u64::MAX,
                )?
            }
            Some(Status::NoMemory) => return Err(IoError::NoMemory),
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
