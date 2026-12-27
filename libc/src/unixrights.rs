//! `SCM_RIGHTS` over AF_UNIX (SKT8, OD392, OD408, OD464; S9-SPEC 9.2): this file applies `unixshim::streamrights` and `unixshim::rights` to the library's calls. The rule (where a
//! stream's rights are, what a receive asks of the kernel, `MSG_CTRUNC`, the end of `MSG_WAITALL`) is in that crate and host-tested against a model; this file is the machine under it.
//!
//! * **What is sent** is a descriptor bundle ([`crate::bundle`], DSC2): a channel holding the records and handles of every descriptor, so up to 253 descriptors are one handle. A
//!   **message socket** (datagram, sequenced packet) writes the handle in the record's own message (`unix.rs`). A **stream** is a socket pair made to carry rights
//!   (`socket_create` with `RIGHTS`): [`sendmsg`] is **one `socket_writev`** that queues the bytes and the bundle's handle together, or neither, and the bundle sits in the receiving
//!   end's ring of at most 64 records until a read takes the record whose first byte it reads. There is no side channel, no second queue to watch, and nothing to count.
//! * **The receiver** ([`recv`], `recvmsg`, and a `MSG_WAITALL` receive) is one `socket_readv` with the flag `RIGHTS` (it always asks: a `recvmsg` must know a record came, to say
//!   `MSG_CTRUNC` when it has no room); a plain `read` or `recv` asks nothing, and the kernel closes the handle of the record it takes (Linux's `read()` drops descriptors). A call
//!   ends at the end of the bytes written with a record, so it takes at most one.
//! * **`MSG_PEEK`** returns the bytes and a **duplicate** of the record's bundle handle, which shares the bundle's queue; [`Bundle::duplicate`] makes it independent: it peeks the front
//!   messages of the bundle with `channel_read` PEEK|DUP|FROM, which duplicates each handle of the message into this process's table (a handle without DUPLICATE is skipped, and its record
//!   left out: `MSG_CTRUNC`), and writes the messages to a new bundle. Every message of the bundle is peeked, each from the serial above the one before (`channel_read` PEEK|DUP|FROM), so a
//!   peek of any number of descriptors up to 253 gets them all, as Linux's does.
//!
//! **Locks.** None of this file's own: the kernel's read claim orders two readers, and a write queues its bytes and its record in one take of the pair's locks, so two writers' rights are
//! never early, late, lost or doubled. A blocked receive or send holds the handles and the description's state, not the descriptor, so a `longjmp` out of the wait leaves nothing open.
//!
//! **What a hostile peer can do.** It can send a handle that is no bundle (a received bundle is read for at most `SCM_MAX_FD` + 8 messages and never waited for, and what holds beyond 253
//! descriptions is closed), or keep its end of a bundle open (the same bound). The records of a received bundle are not believed where they name this program's own namespace: a
//! directory's path is dropped, and a pidfd's pid and koid are the kernel's answer for its handle.
use crate::descflags::{Gate, SHUT_RD};
use crate::errno;
use crate::fd::{self, Entry, Passing};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::{c_int, c_void};
use rt::abi::signals as sg;
use rt::abi::status::Status;
use sockshim::errno::*;
use unixshim::rights::SCM_MAX_FD;
use unixshim::streamrights::{self, Ask, Bundle as BundleRule, ReadOut, ReadWire, RightsOut};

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

impl BundleRule for Bundle {
    /// A bundle that came from a socket holds at least one descriptor (a sender sends rights only for some), which is all a receive needs to know before it reads the bundle: whether the
    /// control buffer has room for one. How many it holds is found when the bundle is read ([`crate::bundle::receive_rights`]).
    fn descriptors(&self) -> usize {
        1
    }

    fn duplicate(&self) -> Option<(Bundle, bool)> {
        // (OQ4: every message of the bundle, each peeked with PEEK|DUP|FROM from the serial above the one before: the cursor only rises, so no message is copied twice, whatever another
        // holder of the bundle reads or puts back meanwhile. The bundle's queue is its own, so what it holds when the walk begins is the whole of it. A message that left before the walk
        // reached it, or a bundle with more messages than a received one is read for, is a cut: `MSG_CTRUNC`)
        let count = rt::sys::channel_record(self.0).map_or(0, |i| i.queued_messages as usize);
        let mut msgs: Vec<fdbundle::Message> = Vec::new();
        let close_all = |hs: &[u64]| {
            for &h in hs.iter().filter(|&&h| h != 0) {
                rt::sys::handle_close(h);
            }
        };
        let give_up = |msgs: &[fdbundle::Message]| {
            for m in msgs {
                close_all(&m.handles);
            }
        };
        let mut bytes: Vec<u8> = Vec::new();
        bytes.try_reserve_exact(fdbundle::MAX_MESSAGE_BYTES).ok()?;
        bytes.resize(fdbundle::MAX_MESSAGE_BYTES, 0);
        let (mut from, mut dropped) = (0u64, false);
        loop {
            // (at the cap of what a received bundle is read for, one more look says whether anything is left: the duplicates it makes are closed, and the walk ends. The room for each
            // message is made before its look, so a failure to make it gives the walk up with nothing delivered)
            let at_cap = msgs.len() == crate::bundle::RIGHTS_MAX_MESSAGES;
            if !at_cap && msgs.try_reserve(1).is_err() {
                give_up(&msgs);
                return None;
            }
            let mut hs = [0u64; fdbundle::MAX_MESSAGE_HANDLES];
            let r = rt::sys::channel_peek_dup_from(
                self.0,
                bytes.as_mut_ptr(),
                bytes.len(),
                hs.as_mut_ptr(),
                hs.len(),
                from,
            );
            if at_cap {
                if r.status() == Some(Status::Ok) {
                    close_all(
                        &hs[..(r.a2 & ((1 << rt::abi::channel_read_flags::SERIAL_SHIFT) - 1))
                            .min(hs.len())],
                    );
                    dropped = true;
                }
                break;
            }
            match r.status() {
                Some(Status::Ok) => {}
                // (nothing at or above the serial: the end of the walk, whether or not the peer is gone)
                Some(Status::ShouldWait | Status::PeerClosed) if !msgs.is_empty() => break,
                _ => {
                    // (a table with no room, or nothing to look at: nothing is delivered, and the call says it cut the control)
                    give_up(&msgs);
                    return None;
                }
            }
            let nh = (r.a2 & ((1 << rt::abi::channel_read_flags::SERIAL_SHIFT) - 1)).min(hs.len());
            let serial = r.a2 >> rt::abi::channel_read_flags::SERIAL_SHIFT;
            from = (serial as u64).saturating_add(1);
            let nb = r.a1.min(bytes.len());
            let Some(st) = fdbundle::without_skipped(&bytes[..nb], &hs[..nh]) else {
                close_all(&hs[..nh]);
                give_up(&msgs);
                return None;
            };
            close_all(&st.unused);
            dropped |= st.dropped;
            msgs.push(st.message);
        }
        // (a message the count had that the walk never met was taken, or held by a reader, before the walk reached it)
        dropped |= msgs.len() < count;
        // (the handles of the copy are the new bundle's now, or closed)
        let b = crate::bundle::seal(&msgs).ok()?;
        Some((Bundle(b), dropped))
    }
}

// ---------------------------------------------------------------------------------------------------------- receive

/// What a receive gives besides bytes.
#[derive(Default)]
pub(crate) struct Received {
    /// The bundle of rights that were due (a peek's: an independent copy).
    pub rights: Option<Bundle>,
    /// A descriptor was cut: `MSG_CTRUNC` (a peek that could not copy them all, or no room in the descriptor table).
    pub cut: bool,
}

/// One `socket_readv` of the stream end `sock` into a window of the caller's buffers.
struct SockWire {
    sock: u64,
}

impl ReadWire for SockWire {
    type H = Bundle;
    type Out = [[u64; 2]];

    fn read(
        &mut self,
        out: &mut [[u64; 2]],
        peek: bool,
        ask: bool,
    ) -> Result<ReadOut<Bundle>, c_int> {
        let flags = if peek {
            rt::abi::socket_read_flags::PEEK
        } else {
            0
        } | if ask {
            rt::abi::socket_read_flags::RIGHTS
        } else {
            0
        };
        let r = rt::sys::socket_xferv(self.sock, false, out, flags);
        match r.status() {
            Some(Status::Ok) => {
                let rights = if !ask || r.a2 == 0 {
                    RightsOut::None
                } else if peek {
                    if r.a2 as u64 == rt::abi::socket_read_flags::PEEK_REFUSED {
                        RightsOut::Cut
                    } else {
                        // (the kernel's duplicate shares the bundle's queue: the caller gets a copy of its own)
                        let shared = Bundle(r.a2 as u64);
                        match shared.duplicate() {
                            Some((d, skipped)) => RightsOut::Dup(d, skipped),
                            None => RightsOut::Cut,
                        }
                    }
                } else {
                    RightsOut::Taken(Bundle(r.a2 as u64))
                };
                Ok(ReadOut { n: r.a1, rights })
            }
            Some(Status::PeerClosed) => Ok(ReadOut {
                n: 0,
                rights: RightsOut::None,
            }),
            Some(Status::ShouldWait) => Err(EAGAIN),
            // (the handle table has no room for the record's handle: nothing was taken)
            Some(Status::Quota) => Err(EMFILE),
            Some(Status::NoMemory) => Err(ENOMEM),
            // (a buffer that is not the caller's memory)
            Some(Status::InvalidArgs) => Err(EFAULT),
            _ => Err(EIO),
        }
    }
}

const EIO: c_int = 5;

/// Read a connected AF_UNIX stream into `iov`, waiting as the description's flags say (`gate`): the bytes, 0 at the end of the stream, or the errno. What was due besides the bytes is
/// in `got`. `ask` is what the call asks of the rights ([`Ask`]); with `waitall` the call goes on until `iov` is full, the stream ends, or a read delivered rights (a call that gives
/// rights ends there, as Linux's does).
pub(crate) fn recv(
    sock: u64,
    iov: &[[u64; 2]],
    ask: Ask,
    gate: Gate,
    got: &mut Received,
) -> Result<usize, c_int> {
    let (peek, waitall) = (ask.peek, ask.waitall);
    let Some(total) = crate::sig::iov_total(iov) else {
        return Err(EINVAL);
    };
    if total == 0 {
        return Ok(0);
    }
    let deadline = gate.rcv_deadline();
    let mut done = 0usize;
    // (T410, D32: one wait of the reader for READABLE as the count it is given, the count the wait's own and the end's mark written by no one. The count is `len` capped by the kernel at
    // the end's mark, or the whole `len` for `MSG_PEEK | MSG_WAITALL`)
    let wait_for = |need: u64| -> Result<(), c_int> {
        let own = (sock, sg::READABLE | sg::PEER_CLOSED | sg::WRITE_CLOSED);
        let mut items: Vec<(u64, u32)> = alloc::vec![own];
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
            gate.may_wait(),
            &mut |n| {
                crate::sig::probe_bytes(sock, sg::READABLE | sg::PEER_CLOSED | sg::WRITE_CLOSED, n)
            },
            &mut || {
                gate.local_flags().unwrap_or_else(|| gate.flags()) & crate::descflags::NONBLOCK == 0
            },
            &mut |n| wait_for(n),
        )
        .err();
    }
    loop {
        let mut window = crate::sig::iov_window(
            iov,
            done,
            (total - done).min(rt::abi::limits::SOCKET_IO_MAX),
        )?;
        let r = streamrights::recv(&mut SockWire { sock }, &mut window[..], ask);
        match r {
            Ok(g) => {
                done += g.n;
                let go_on = waitall && streamrights::waitall_continues(done, total, &g, peek);
                got.cut |= g.ctrunc;
                if let Some((b, _)) = g.rights {
                    got.rights = Some(b);
                }
                if !go_on {
                    return Ok(done);
                }
            }
            Err(EAGAIN) => {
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
                }
            }
            Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
        }
    }
}

/// `read`, `readv`, `recv` of a connected AF_UNIX stream whose caller has no control buffer: any rights that arrive are closed. `-1` and `errno`, or the count. Only a `MSG_WAITALL`
/// receive comes here (it must end at a read that delivered rights); the others are the stream code's plain read, which asks nothing.
pub(crate) fn read_into(
    sock: u64,
    iov: &[[u64; 2]],
    peek: bool,
    waitall: bool,
    gate: Gate,
) -> isize {
    let ask = Ask {
        peek,
        waitall,
        ctl_room: None,
    };
    let mut got = Received::default();
    match recv(sock, iov, ask, gate, &mut got) {
        Ok(n) => n as isize,
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

/// `recvmsg` of a connected AF_UNIX stream (`None`: `fd` is not one): the count or `-1`, and what came with it. `ctl_room` is the bytes of the control buffer.
pub(crate) fn recvmsg(
    fd: c_int,
    iov: &[[u64; 2]],
    flags: c_int,
    ctl_room: usize,
) -> Option<(isize, Received)> {
    let Some(Entry::Stream(s)) = fd::lookup(fd) else {
        return None;
    };
    if !s.rights {
        return None;
    }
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
    let ask = Ask {
        peek: fl.peek,
        waitall: fl.waitall,
        ctl_room: Some(ctl_room),
    };
    let mut got = Received::default();
    let r = match recv(sock, iov, ask, gate, &mut got) {
        Ok(n) => n as isize,
        Err(e) => {
            errno::set(e);
            -1
        }
    };
    Some((r, got))
}

// ---------------------------------------------------------------------------------------------------------- send

/// Send `iov` with `rights` on a connected AF_UNIX stream: one `socket_writev` that queues the bytes it takes and the bundle's handle together (a short write keeps the record with the
/// bytes it took), then the rest as a write that follows, short if it cannot all go and never an error once the rights are sent. The count of bytes sent, or the errno; the bundle is
/// closed (dropped) when nothing was sent.
fn send_stream(
    sock: u64,
    iov: &[[u64; 2]],
    rights: Bundle,
    nosignal: bool,
    gate: Gate,
) -> Result<usize, c_int> {
    // (rights with no byte are refused, as on Linux)
    match crate::sig::iov_total(iov) {
        None | Some(0) => return Err(EINVAL),
        Some(_) => {}
    }
    let mut h = rights.into_raw();
    let r = crate::sig::stream_writev_rights(sock, iov, nosignal, gate, true, &mut h);
    if h != 0 {
        // (the kernel did not take it: nothing was queued with it, and the handle is still ours to close)
        rt::sys::handle_close(h);
    }
    r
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
        if !s.rights {
            return fail(EINVAL);
        }
        let gate = s.flags.gate().dontwait(dontwait);
        let sock = s.h;
        // (a blocked send holds the handles, not the descriptions: as in `read`)
        drop(s);
        drop(u);
        match send_stream(sock, iov, bundle, nosignal, gate) {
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
