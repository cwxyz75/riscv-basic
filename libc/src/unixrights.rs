//! `SCM_RIGHTS` over AF_UNIX (SKT8, OD392, OD408; S9-SPEC 9.2): this file applies `unixshim::rights` to the library's calls. The decisions (the side message, the control messages, the
//! order of a receive's steps) are in that crate and host-tested against a model; this file is the machine under them.
//!
//! * **What is sent** is a descriptor bundle ([`crate::bundle`], DSC2): a channel holding the records and handles of every descriptor, so up to 253 descriptors are one handle. A
//!   **message socket** (datagram, sequenced packet) writes the handle in the record's own message (`unix.rs`). A **stream** writes it in its **side channel**, in one message with the
//!   bytes sent with it and the count of bytes the socket had queued, so one `channel_write` sends both or neither ([`sendmsg`]).
//! * **The receiver of a stream** ([`recv`]) reads the socket's counts, peeks the side channel, and reads the socket only up to the front message's offset; a message that is due is
//!   taken and given with its bytes. Every call that reads a connected AF_UNIX stream goes through it (`fd.rs` asks the stream for its [`Side`]).
//!
//! **What a read leaves of a side message (D33).** A call whose buffer holds only part of a side message's bytes takes **a prefix of the message from the kernel's queue**
//! (`channel_read` with PARTIAL, named by the token a peek gave) and the rest **stays in that queue**, first, with no rights: so no part of a message is anywhere but the side
//! channel, and every holder of the description (a `fork` child, a process that was sent it, a started program) reads the rest, in order, whichever took the first part. Its bytes are
//! copied to the program's buffer before they are taken from the queue, so a bad buffer (`EFAULT`) leaves the message whole, and a holder that was overtaken by another takes nothing
//! twice (it forgets its copy and looks again). The rights arrive with the first byte, once. The side channel is the same whether or not `unixd` is there: a read asks it for nothing.
//!
//! **Locks.** `Side::send` (the description's send lock) is held over the read of the socket's count and the write of the message, never over a wait for room. There is no read lock: the
//! queue is the state, and the kernel orders two holders' reads. `Side::scratch` is a leaf (the copy to and from the program's memory). **Two processes** that share the description
//! may split the bytes between them, as on Linux, and the channel gives each side message (or each part of one) to one of them; a reader that takes bytes while another takes the
//! message looks again from the counts. **While another process's read of a prefix of a side message is between its take and its commit
//! (D34, ABI 41.3) the end is busy** (`PREFIX_FREE` is down, and a peek of a prefix is BAD_STATE): this receive does not look past the held message and does not read the socket, it
//! waits for `PREFIX_FREE` (`Got::BlockSide`: the wait of one call of the kernel's, which waits for nothing; a non-blocking description waits for it too, as Linux's read waits for the
//! socket's lock) and looks again, so the rest of a message is never given after the bytes that follow it. **The read of the socket is UP TO a position** (`socket_readv`'s UPTO, D35, ABI 41.4: the side message's offset, or what the counts say was written): whatever another holder has read since the counts, this read takes only bytes before it (none, and a success of 0 bytes, if the socket has been read that far: the counts are read again), so bytes are never read past the offset of a message the receiver meant to stop at, each holder's view of the stream only goes forward, and no lost race is an error or a retry. Two processes that write at once may likewise queue each other's bytes between the offset and the message, and the rights
//! are given late. A plain `write` or the rest of a long `sendmsg` does not take `Side::send` (it would hold it over the wait for room), so a second **thread** of one process may do the
//! same: the rights are given late, never early or twice or lost.
//!
//! **What a hostile peer can do.** It can queue junk or a well-formed message with an offset it never wrote: the receiver drops it with its rights, and no read waits for it. A front
//! message is a continuation only when the kernel says part of it was read (its token): a message with no handle is not taken for one. It can keep its end of a bundle open: a received
//! bundle is read for at most `SCM_MAX_FD` + 8 messages and never waited for, and what it holds beyond 253 descriptions is closed. The records of a received bundle are not believed where
//! they name this program's own namespace: a directory's path is dropped, and a pidfd's pid and koid are the kernel's answer for its handle. A blocked receive or send holds the handles
//! and a `Weak` link, not the description, so a `longjmp` out of the wait leaves nothing open.
use crate::descflags::{Gate, SHUT_RD};
use crate::errno;
use crate::fd::{self, Entry, Passing};
use crate::unix::{gather_via, scatter_via, Scratch};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::ffi::{c_int, c_void};
use rt::abi::channel_read_flags::{token_delivered, TOKEN_SHIFT};
use rt::abi::signals as sg;
use rt::abi::status::Status;
use rt::sync::Mutex;
use sockshim::errno::*;
use unixshim::rights::{
    self, Counts, Delivered, Front, Got, RecvWire, SendWire, SCM_MAX_FD, SIDE_BYTES_MAX,
    SIDE_HEADER,
};

const EIO: c_int = 5;

/// The bundle's channel end, which closes (and with it every handle still queued in it) when this goes.
pub(crate) struct Bundle(pub(crate) u64);

impl Bundle {
    /// The handle, no longer this value's to close.
    pub(crate) fn into_raw(self) -> u64 {
        let h = self.0;
        core::mem::forget(self);
        h
    }
}

impl Drop for Bundle {
    fn drop(&mut self) {
        rt::sys::handle_close(self.0);
    }
}

/// A connected stream's side channel and what goes with it.
pub(crate) struct Side {
    /// This end of the side channel (the peer's write is its read). Closed with the description's stream.
    pub(crate) h: u64,
    /// The description's send lock.
    send: Mutex<()>,
    /// The scratch pair of the copies to and from the program's memory.
    scratch: Mutex<Option<Scratch>>,
}

impl Side {
    pub(crate) fn new(h: u64) -> Arc<Side> {
        Arc::new(Side {
            h,
            send: Mutex::new(()),
            scratch: Mutex::new(None),
        })
    }

    /// Something is here to read that the socket's signals do not say: a side message, or what of one a read left.
    pub(crate) fn readable(&self) -> bool {
        rt::sys::object_signals(self.h).a1 as u32 & sg::READABLE != 0
    }

    /// What a call that is told of the stream's description's side takes.
    pub(crate) fn reference(self: &Arc<Self>) -> SideRef {
        SideRef {
            side: Arc::downgrade(self),
            h: self.h,
        }
    }
}

/// What a blocked receive holds of a side channel: not the channel's state (a signal's handler may `longjmp` out of the wait, which would leave the `Arc` held for good, the
/// side channel open and every bundle queued in it never closed), but a weak link and the handle's number. Each pass upgrades it for the length of the pass, and the wait holds none.
#[derive(Clone)]
pub(crate) struct SideRef {
    side: Weak<Side>,
    h: u64,
}

impl Drop for Side {
    fn drop(&mut self) {
        Scratch::discard(self.scratch.get_mut());
        rt::sys::handle_close(self.h);
    }
}

fn status_errno(r: &rt::Ret) -> c_int {
    match Status::from_code(r.status) {
        Some(Status::ShouldWait) => EAGAIN,
        Some(Status::PeerClosed) => EPIPE,
        Some(Status::NoMemory | Status::Quota) => ENOBUFS,
        _ => EIO,
    }
}

// ---------------------------------------------------------------------------------------------------------- receive

/// What a receive gives besides bytes.
#[derive(Default)]
pub(crate) struct Received {
    /// The bundle of rights that were due.
    pub rights: Option<Bundle>,
    /// A `MSG_PEEK` met rights, which stay queued.
    pub cut: bool,
}

struct RecvW<'a> {
    side: &'a Side,
    sock: u64,
    iov: &'a [[u64; 2]],
    done: usize,
    total: usize,
}

/// What a peek of the side channel found.
enum Peeked {
    /// An empty queue.
    Empty,
    /// Another reader's read of a prefix holds a message (BAD_STATE: a peek has no token to be wrong, so this is the only way it gets it): wait for PREFIX_FREE.
    Busy,
    /// The front: `(bytes it still has, handles, token)`.
    Front(usize, usize, u64),
}

/// A peek of the side channel's front.
fn peek_front(side: &Side, buf: &mut [u8]) -> Result<Peeked, c_int> {
    let r = rt::sys::channel_peek_part(side.h, buf.as_mut_ptr(), buf.len());
    match Status::from_code(r.status) {
        Some(Status::Ok) => Ok(Peeked::Front(
            r.a1,
            r.a2 & 0xff,
            (r.a2 as u64) >> TOKEN_SHIFT,
        )),
        Some(Status::ShouldWait | Status::PeerClosed) => Ok(Peeked::Empty),
        Some(Status::BadState) => Ok(Peeked::Busy),
        _ => Err(EIO),
    }
}

impl RecvWire for RecvW<'_> {
    type R = Bundle;

    fn counts(&mut self) -> Result<Counts, c_int> {
        // (the signals first: an end that was marked before the record was read is the end of what the record counts)
        let s = rt::sys::object_signals(self.sock).a1 as u32;
        let eof = s & (sg::PEER_CLOSED | sg::WRITE_CLOSED) != 0;
        let r = rt::sys::socket_record(self.sock).map_err(|_| EIO)?;
        Ok(Counts {
            written: r.written,
            read: r.read,
            eof,
        })
    }

    fn front(&mut self) -> Result<Front, c_int> {
        let mut head = [0u8; SIDE_HEADER];
        let (size, handles, token) = match peek_front(self.side, &mut head)? {
            Peeked::Empty => return Ok(Front::None),
            Peeked::Busy => return Ok(Front::Busy),
            Peeked::Front(size, handles, token) => (size, handles, token),
        };
        // (a message a read took the first part of: only the kernel says so, by the token)
        Ok(rights::classify(
            &head,
            size,
            handles,
            token_delivered(token) > 0,
            token,
        ))
    }

    fn front_bytes(
        &mut self,
        token: u64,
        skip: usize,
        max: usize,
    ) -> Result<Option<Vec<u8>>, c_int> {
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve_exact(skip + max).map_err(|_| ENOMEM)?;
        buf.resize(skip + max, 0);
        match peek_front(self.side, &mut buf)? {
            Peeked::Front(size, _, t) if t == token => {
                let have = size.min(buf.len());
                buf.truncate(have);
                Ok(Some(buf.split_off(skip.min(have))))
            }
            // (another reader took it, or a part of it, since the look)
            _ => Ok(None),
        }
    }

    fn consume(
        &mut self,
        token: u64,
        upto: usize,
        rights: bool,
    ) -> Result<Option<Option<Bundle>>, c_int> {
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve_exact(upto).map_err(|_| ENOMEM)?;
        buf.resize(upto, 0);
        let mut hs = [0u64; 1];
        let r = rt::sys::channel_read_part(
            self.side.h,
            token,
            buf.as_mut_ptr(),
            upto,
            hs.as_mut_ptr(),
            usize::from(rights),
        );
        match Status::from_code(r.status) {
            Some(Status::Ok) => {
                if rights {
                    if r.a2 != 1 {
                        return Err(EIO);
                    }
                    Ok(Some(Some(Bundle(hs[0]))))
                } else {
                    Ok(Some(None))
                }
            }
            // (not the front any more: another reader took it)
            Some(Status::BadState | Status::ShouldWait | Status::PeerClosed) => Ok(None),
            // (a message that cannot be read in part, a call's request shaped like a side message: it is not ours, dropped as junk, and the receive looks again)
            Some(Status::BufferTooSmall) => self.discard(token, r.a1, r.a2).map(|_| None),
            Some(Status::NoMemory) => Err(ENOMEM),
            Some(Status::Quota) => Err(EMFILE),
            _ => Err(EIO),
        }
    }

    fn discard(&mut self, token: u64, size: usize, handles: usize) -> Result<bool, c_int> {
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve_exact(size.max(1)).map_err(|_| ENOMEM)?;
        buf.resize(size.max(1), 0);
        let mut hs = [0u64; rt::abi::limits::MAX_MSG_HANDLES];
        let r = rt::sys::channel_read_part(
            self.side.h,
            token,
            buf.as_mut_ptr(),
            size,
            hs.as_mut_ptr(),
            handles.min(hs.len()),
        );
        match Status::from_code(r.status) {
            Some(Status::Ok) => {
                for &h in &hs[..r.a2.min(hs.len())] {
                    rt::sys::handle_close(h);
                }
                Ok(true)
            }
            Some(Status::BadState | Status::ShouldWait | Status::PeerClosed) => Ok(false),
            _ => Err(EIO),
        }
    }

    fn put(&mut self, bytes: &[u8]) -> Result<usize, c_int> {
        let n = bytes.len().min(self.total - self.done);
        if n == 0 {
            return Ok(0);
        }
        let window = crate::sig::iov_window(self.iov, self.done, n)?;
        let got = scatter_via(&self.side.scratch, &bytes[..n], &window)?;
        self.done += got;
        Ok(got)
    }

    fn rewind(&mut self, n: usize) {
        self.done = self.done.saturating_sub(n);
    }

    fn room(&self) -> usize {
        self.total - self.done
    }

    fn socket_read(&mut self, max: usize, peek: bool, upto: u64) -> Result<usize, c_int> {
        let n = max
            .min(self.total - self.done)
            .min(rt::abi::limits::SOCKET_IO_MAX);
        let window = crate::sig::iov_window(self.iov, self.done, n)?;
        // (UP TO the position the counts and the side message name: another holder's read since cannot carry this one past it, D35)
        let flags = rt::abi::socket_read_flags::upto(upto)
            | if peek {
                rt::abi::socket_read_flags::PEEK
            } else {
                0
            };
        let r = rt::sys::socket_xferv(self.sock, false, &window, flags);
        match r.status() {
            Some(Status::Ok) => {
                self.done += r.a1;
                Ok(r.a1)
            }
            Some(Status::PeerClosed) => Ok(0),
            Some(Status::ShouldWait) => Err(EAGAIN),
            // (a buffer that is not the caller's memory)
            Some(Status::InvalidArgs) => Err(EFAULT),
            _ => Err(EIO),
        }
    }
}

/// Read a connected AF_UNIX stream into `iov`, waiting as the description's flags say (`gate`): the bytes, 0 at the end of the stream, or the errno. What was due besides the bytes is
/// in `got`. `waitall` (`MSG_WAITALL`) goes on until `iov` is full, the stream ends, or rights were given (a call that gives rights ends there, as Linux's does).
pub(crate) fn recv(
    side_ref: &SideRef,
    sock: u64,
    iov: &[[u64; 2]],
    peek: bool,
    waitall: bool,
    gate: Gate,
    got: &mut Received,
) -> Result<usize, c_int> {
    let Some(total) = crate::sig::iov_total(iov) else {
        return Err(EINVAL);
    };
    if total == 0 {
        return Ok(0);
    }
    let deadline = gate.rcv_deadline();
    let mut done = 0usize;
    // (T410, D32: one wait of the reader for READABLE as the count it is given (the socket's own signals, and the side channel's: a message may be all that wakes it), the count
    // the wait's own and the end's mark written by no one. The count is `len` capped by the kernel at the end's mark, or the whole `len` for `MSG_PEEK | MSG_WAITALL`)
    let wait_for = |need: u64| -> Result<(), c_int> {
        // (a call that finds its bytes pays one probe of the socket alone, a poll of its own count (deadline 0), not the wait of the whole set: a read of a pipe takes one call)
        if need != 0 {
            let flags = if need & waitcore::CAPPED != 0 {
                rt::abi::wait_flags::CAPPED
            } else {
                0
            };
            let r = rt::sys::object_wait_bytes(
                sock,
                sg::READABLE | sg::PEER_CLOSED | sg::WRITE_CLOSED,
                need as u32,
                flags,
                0,
            );
            if r.status() == Some(Status::Ok) {
                return Ok(());
            }
        }
        let own = (sock, sg::READABLE | sg::PEER_CLOSED | sg::WRITE_CLOSED);
        let sidew = (side_ref.h, sg::READABLE);
        let mut items: Vec<(u64, u32)> = alloc::vec![own, sidew];
        items.extend(gate.shut_rd_binding());
        match crate::sig::wait_any_bytes(&items, &[need], deadline, deadline == u64::MAX) {
            crate::sig::Wait::Interrupted => Err(EINTR),
            crate::sig::Wait::NoRoom => Err(ENOMEM),
            crate::sig::Wait::Timeout => Err(EAGAIN),
            crate::sig::Wait::Ready(_) => Ok(()),
        }
    };
    // (a blocking call takes nothing before `min(SO_RCVLOWAT, len)` bytes are queued, or the stream has ended; with `MSG_PEEK | MSG_WAITALL` it waits for all of `len`. A wait that
    // ends in an error with bytes queued below the mark still takes them, as Linux's does: the error is told only if the read finds nothing)
    // (a shared description's flags cost an `object_signals`: asked only once a call has met `Block`, as a pipe's read does (DSC3); a SHUT_RD already set ends the single wait at once)
    let mut late: Option<c_int> = None;
    if !gate.local_flags().is_some_and(|f| f & SHUT_RD != 0) {
        late = crate::lowat::wait_queued_first(
            total,
            peek && waitall,
            &mut || {
                gate.local_flags().unwrap_or_else(|| gate.flags()) & crate::descflags::NONBLOCK == 0
            },
            &mut |n| wait_for(n),
        )
        .err();
    }
    loop {
        // (the description was closed under the call: there is nothing to read)
        let Some(side) = side_ref.side.upgrade() else {
            return if done > 0 { Ok(done) } else { Err(EBADF) };
        };
        let mut w = RecvW {
            side: &side,
            sock,
            iov,
            done,
            total,
        };
        let r = rights::recv(&mut w, peek);
        done = w.done;
        // (nothing of the description is held from here: the wait below may be left by a `longjmp`)
        drop(side);
        match r {
            Ok(Got::Data { n, rights }) => {
                match rights {
                    Delivered::Taken(b) => got.rights = Some(b),
                    Delivered::Pending => got.cut = true,
                    Delivered::None => {}
                }
                if n == 0 || done >= total || !waitall || peek || got.rights.is_some() || got.cut {
                    return Ok(done);
                }
            }
            Ok(Got::Eof) => return Ok(done),
            Ok(Got::Block) => {
                if done > 0 && !waitall {
                    return Ok(done);
                }
                let flags = gate.flags();
                if flags & SHUT_RD != 0 {
                    return Ok(done);
                }
                if flags & crate::descflags::NONBLOCK != 0 {
                    return if done > 0 { Ok(done) } else { Err(EAGAIN) };
                }
                if let Some(e) = late {
                    return if done > 0 { Ok(done) } else { Err(e) };
                }
                // (the wait is for what this call still needs, `total - done`, not for the end's whole mark: a `MSG_WAITALL` that has read part of it must hear the last bytes)
                let waited = match crate::lowat::wait_queued(
                    total - done,
                    peek && waitall,
                    &mut || true,
                    &mut |n| wait_for(n),
                ) {
                    Ok(true) => Ok(()),
                    Ok(false) => wait_for(0),
                    Err(e) => Err(e),
                };
                if let Err(e) = waited {
                    // (bytes queued below the count are still taken, as Linux's loop does: look once more, and the error is told only if the read finds nothing)
                    late = Some(e);
                    continue;
                }
            }
            Ok(Got::BlockSide) => {
                if done > 0 && !waitall {
                    return Ok(done);
                }
                // (another reader holds a message of the side channel for the length of one call of the kernel's, which waits for nothing: this call waits for PREFIX_FREE, which is up
                // when none does, and then looks again. A non-blocking description waits too: Linux's read waits for the socket's lock as long. Only a signal ends it, with EINTR)
                if gate.flags() & SHUT_RD != 0 {
                    // (the binding of SHUT_RD is a level: a wait that names it ends at once for as long as the end is shut, which would be a poll)
                    return Ok(done);
                }
                let mut items: Vec<(u64, u32)> = alloc::vec![(side_ref.h, sg::PREFIX_FREE)];
                items.extend(gate.shut_rd_binding());
                match crate::sig::wait_any(&items, u64::MAX, true) {
                    crate::sig::Wait::Interrupted => {
                        return if done > 0 { Ok(done) } else { Err(EINTR) }
                    }
                    crate::sig::Wait::NoRoom => {
                        return if done > 0 { Ok(done) } else { Err(ENOMEM) }
                    }
                    crate::sig::Wait::Timeout | crate::sig::Wait::Ready(_) => {}
                }
            }
            Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
        }
    }
}

/// `read`, `readv`, `recv` of a connected AF_UNIX stream whose caller has no use for rights: any that arrive are closed. `-1` and `errno`, or the count.
pub(crate) fn read_into(
    side: &SideRef,
    sock: u64,
    iov: &[[u64; 2]],
    peek: bool,
    waitall: bool,
    gate: Gate,
) -> isize {
    let mut got = Received::default();
    match recv(side, sock, iov, peek, waitall, gate, &mut got) {
        Ok(n) => n as isize,
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

/// `recvmsg` of a connected AF_UNIX stream (`None`: `fd` is not one): the count or `-1`, and what came with it.
pub(crate) fn recvmsg(fd: c_int, iov: &[[u64; 2]], flags: c_int) -> Option<(isize, Received)> {
    let Some(Entry::Stream(s)) = fd::lookup(fd) else {
        return None;
    };
    let side = s.side.as_ref()?.reference();
    let fl = match crate::socket::recv_flags(flags) {
        Ok(f) => f,
        Err(e) => {
            errno::set(e);
            return Some((-1, Received::default()));
        }
    };
    if let Err(e) = s.share() {
        errno::set(e);
        return Some((-1, Received::default()));
    }
    let gate = s.flags.gate().dontwait(fl.dontwait);
    let sock = s.h;
    // (as in `read`: a blocked receive holds the handles and the description's own state, not the descriptor)
    drop(s);
    let mut got = Received::default();
    let r = match recv(&side, sock, iov, fl.peek, fl.waitall, gate, &mut got) {
        Ok(n) => n as isize,
        Err(e) => {
            errno::set(e);
            -1
        }
    };
    Some((r, got))
}

/// What is queued to read beside the socket's bytes: the bytes of the front side message (what is left of one a read took a part of, or a whole one's after its header).
pub(crate) fn extra_queued(side: &Side) -> u64 {
    let mut head = [0u8; SIDE_HEADER];
    match peek_front(side, &mut head) {
        Ok(Peeked::Front(size, handles, token)) => {
            match rights::classify(&head, size, handles, token_delivered(token) > 0, token) {
                Front::Cont { .. } => size as u64,
                Front::Fresh { size, .. } => (size - SIDE_HEADER) as u64,
                _ => 0,
            }
        }
        _ => 0,
    }
}

// ---------------------------------------------------------------------------------------------------------- send

struct SendW<'a> {
    side: &'a Side,
    sock: u64,
}

impl SendWire for SendW<'_> {
    type R = Bundle;

    fn peer_written(&mut self) -> Result<u64, c_int> {
        rt::sys::socket_record(self.sock)
            .map(|r| r.peer_written)
            .map_err(|_| EIO)
    }

    fn queue(&mut self, side: &[u8], rights: Bundle) -> Result<(), (c_int, Bundle)> {
        let hs = [rights.0];
        let r = rt::sys::channel_write(self.side.h, side.as_ptr(), side.len(), hs.as_ptr(), 1);
        if r.status == 0 {
            // (the handle is the channel's now)
            let _ = rights.into_raw();
            Ok(())
        } else {
            Err((status_errno(&r), rights))
        }
    }
}

/// Send the first bytes of `iov` with `rights` on a connected AF_UNIX stream, then the rest as a write of the socket. The count of bytes sent, or the errno.
fn send_stream(
    side_ref: &SideRef,
    sock: u64,
    iov: &[[u64; 2]],
    rights: Bundle,
    nosignal: bool,
    gate: Gate,
) -> Result<usize, c_int> {
    let Some(total) = crate::sig::iov_total(iov) else {
        return Err(EINVAL);
    };
    // (rights with no byte are refused, as on Linux)
    if total == 0 {
        return Err(EINVAL);
    }
    let first = total.min(SIDE_BYTES_MAX);
    let mut bytes: Vec<u8> = Vec::new();
    bytes.try_reserve_exact(first).map_err(|_| ENOMEM)?;
    bytes.resize(first, 0);
    let window = crate::sig::iov_window(iov, 0, first)?;
    {
        let side = side_ref.side.upgrade().ok_or(EBADF)?;
        gather_via(&side.scratch, &window, &mut bytes)?;
    }
    let deadline = gate.snd_deadline();
    let mut rights = rights;
    loop {
        // (the peer shut its read side, or is gone: nothing is sent, and no bundle is left in a channel nobody reads)
        if rt::sys::object_signals(sock).a1 as u32 & (sockshim::PEER_SHUT_RD | sg::PEER_CLOSED) != 0
        {
            return broken(nosignal);
        }
        // (the description is held for the one pass, and not over the wait: a handler may `longjmp` out of it)
        let r = {
            let side = side_ref.side.upgrade().ok_or(EBADF)?;
            let _lock = side.send.lock();
            rights::send(&mut SendW { side: &side, sock }, &bytes, rights)
        };
        match r {
            Ok(_) => break,
            Err((e, back)) => {
                rights = back;
                match e {
                    EAGAIN => {
                        // (nothing was sent: a full side channel is waited for, or is `EAGAIN`, and the rights are not sent twice)
                        if gate.flags() & crate::descflags::NONBLOCK != 0 {
                            return Err(EAGAIN);
                        }
                        let w = crate::sig::wait_any(
                            &[(side_ref.h, sg::WRITABLE | sg::PEER_CLOSED)],
                            deadline,
                            deadline == u64::MAX,
                        );
                        match w {
                            crate::sig::Wait::Interrupted => return Err(EINTR),
                            crate::sig::Wait::NoRoom => return Err(ENOMEM),
                            crate::sig::Wait::Timeout => return Err(EAGAIN),
                            crate::sig::Wait::Ready(_) => {}
                        }
                    }
                    EPIPE => return broken(nosignal),
                    e => return Err(e),
                }
            }
        }
    }
    if first == total {
        return Ok(first);
    }
    // the rest, as a write that follows: short if it cannot all go, and never an error once the rights are sent
    let Ok(rest) = crate::sig::iov_window(iov, first, total - first) else {
        return Ok(first);
    };
    match crate::sig::stream_writev(sock, &rest, nosignal, gate, true) {
        Ok(k) => Ok(first + k),
        Err(_) => Ok(first),
    }
}

fn broken(nosignal: bool) -> Result<usize, c_int> {
    if !nosignal {
        crate::sig::sigpipe();
    }
    Err(EPIPE)
}

/// The descriptors `fds` as one bundle: `Err` for a number that is not open (`EBADF`), or a kind that cannot be passed (an epoll set: another process's numbers are not this one's, so
/// the set could not be rebuilt there, `EINVAL`).
pub(crate) fn bundle_of(fds: &[c_int]) -> Result<(Bundle, Vec<Arc<fd::File>>), c_int> {
    if fds.len() > SCM_MAX_FD {
        return Err(EINVAL);
    }
    let mut entries: Vec<(usize, Entry)> = Vec::new();
    entries.try_reserve_exact(fds.len()).map_err(|_| ENOMEM)?;
    for (i, &n) in fds.iter().enumerate() {
        match fd::lookup_raw(n) {
            None => return Err(EBADF),
            Some(Entry::Epoll(_)) => return Err(EINVAL),
            Some(e) => entries.push((i, e)),
        }
    }
    let mut p = Passing {
        appends: Vec::new(),
        entries,
        cwd: None,
    };
    let h = crate::bundle::send(&mut p)?;
    Ok((Bundle(h), core::mem::take(&mut p.appends)))
}

/// `sendmsg` of a message that carries `SCM_RIGHTS` of `fds`, on `fd` (an AF_UNIX socket). The count of bytes or `-1` and `errno`.
pub(crate) unsafe fn sendmsg(
    fd: c_int,
    iov: &[[u64; 2]],
    flags: c_int,
    name: *const c_void,
    namelen: u32,
    fds: &[c_int],
) -> isize {
    let fail = |e: c_int| -> isize {
        errno::set(e);
        -1
    };
    let (dontwait, nosignal) = match crate::socket::send_flags(flags) {
        Ok(f) => f,
        Err(e) => return fail(e),
    };
    let u = match fd::lookup_raw(fd) {
        None => return fail(EBADF),
        Some(Entry::Unix(u)) => u,
        // (rights are an AF_UNIX thing: another socket does not know the message, a descriptor that is no socket is not one)
        Some(Entry::Socket(_)) => return fail(EINVAL),
        Some(_) => return fail(ENOTSOCK),
    };
    let (bundle, appends) = match bundle_of(fds) {
        Ok(b) => b,
        Err(e) => return fail(e),
    };
    let r = if let Some(crate::fd::Entry::Stream(s)) = u.io_entry() {
        if !name.is_null() && namelen != 0 {
            return fail(EISCONN);
        }
        if s.shut_wr.load(core::sync::atomic::Ordering::Relaxed) {
            if !nosignal {
                crate::sig::sigpipe();
            }
            return fail(EPIPE);
        }
        let gate = s.flags.gate().dontwait(dontwait);
        let (sock, side) = (s.h, s.side.as_ref().map(|x| x.reference()));
        let Some(side) = side else {
            return fail(EINVAL);
        };
        // (a blocked send holds the handles and the weak link, not the descriptions: as in `read`)
        drop(s);
        drop(u);
        match send_stream(&side, sock, iov, bundle, nosignal, gate) {
            Ok(n) => n as isize,
            Err(e) => fail(e),
        }
    } else {
        crate::unix::send_msg_rights(&u, iov, flags, name, namelen, bundle)
    };
    if r >= 0 {
        // (what was sent: a file with no stream of its own is written at its end by both sides from now on)
        for f in &appends {
            f.set_append();
        }
    }
    r
}
