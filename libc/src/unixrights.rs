//! `SCM_RIGHTS` over AF_UNIX (SKT8, OD392, OD408; S9-SPEC 9.2): this file applies `unixshim::rights` to the library's calls. The decisions (the side message, the control messages, the
//! order of a receive's steps) are in that crate and host-tested against a model; this file is the machine under them.
//!
//! * **What is sent** is a descriptor bundle ([`crate::bundle`], DSC2): a channel holding the records and handles of every descriptor, so up to 253 descriptors are one handle. A
//!   **message socket** (datagram, sequenced packet) writes the handle in the record's own message (`unix.rs`). A **stream** writes it in its **side channel**, in one message with the
//!   bytes sent with it and the count of bytes the socket had queued, so one `channel_write` sends both or neither ([`sendmsg`]).
//! * **The receiver of a stream** ([`recv`]) reads the socket's counts, peeks the side channel, and reads the socket only up to the front message's offset; a message that is due is
//!   taken and given with its bytes. Every call that reads a connected AF_UNIX stream goes through it (`fd.rs` asks the stream for its [`Side`]).
//!
//! **Locks.** `Side::st` (the description's read lock, and what a taken message leaves of its bytes) is held over one pass of the receive's steps (three or four system calls, none of
//! which waits), never over a wait. `Side::send` (the description's send lock) is held over the read of the socket's count and the write of the message, never over a wait for room.
//! Each is one per description, taken by the calls that move bytes of that one socket; neither is taken with another held. `Side::scratch` is a leaf (the copy to and from the
//! program's memory). **Two processes** that share the description do not share these locks: they may split the bytes between them, as on Linux, and the channel gives each side
//! message to one of them; a reader that takes bytes while another takes the message looks again from the counts. The one thing a second process can do is read bytes past a message
//! another reads, between that one's counts and its read: the rights are then given a call late (never early, never twice, never lost). Two processes that write at once may
//! likewise queue each other's bytes between the offset and the message, and the rights are given late.
//! A plain `write` or the rest of a long `sendmsg` does not take `Side::send` (it would hold it over the wait for room), so a second **thread** of one process may do the same: the
//! rights are given late, never early or twice or lost.
//!
//! **What a hostile peer can do.** It can queue junk or a well-formed message with an offset it never wrote: the receiver drops it with its rights, and no read waits for it. It
//! can keep its end of a bundle open: a received bundle is read for at most `SCM_MAX_FD` + 8 messages and never waited for, and what it holds beyond 253 descriptions is closed.
//! The records of a received bundle are not believed where they name this program's own namespace: a directory's path is dropped, and a pidfd's pid and koid are the kernel's answer
//! for its handle. A blocked receive or send holds the handles and a `Weak` link, not the description, so a `longjmp` out of the wait leaves nothing open.
//!
//! **A limit (D32).** A side message is taken whole; when a call's buffer holds only part of its bytes, the rest are kept in this process (`Side::st`), where another holder of the
//! description, or one the socket is passed to, does not see them. A buffer as large as the sender's (at most 32 KiB) never meets it.
use crate::descflags::{Gate, SHUT_RD};
use crate::errno;
use crate::fd::{self, Entry, Passing, Stream};
use crate::unix::{gather_via, scatter_via, Scratch};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::ffi::{c_int, c_void};
use rt::abi::signals as sg;
use rt::abi::status::Status;
use rt::sync::Mutex;
use sockshim::errno::*;
use unixshim::rights::{
    self, Counts, Delivered, Front, Got, Held, RecvWire, SendWire, Side as SideMsg, SCM_MAX_FD,
    SIDE_BYTES_MAX, SIDE_HEADER,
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
    /// The description's read lock, and the message a call took and did not give out whole (or took and found not due).
    st: Mutex<Option<Held<Bundle>>>,
    /// The description's send lock.
    send: Mutex<()>,
    /// The scratch pair of the copies to and from the program's memory.
    scratch: Mutex<Option<Scratch>>,
    /// The stream this belongs to (to tell the sets that watch it of what no signal says).
    stream: Weak<Stream>,
}

impl Side {
    pub(crate) fn new(h: u64, stream: Weak<Stream>) -> Arc<Side> {
        Arc::new(Side {
            h,
            st: Mutex::new(None),
            send: Mutex::new(()),
            scratch: Mutex::new(None),
            stream,
        })
    }

    /// Something is here to read that the socket's signals do not say: a side message, or what of one was not all given.
    pub(crate) fn readable(&self) -> bool {
        self.st.lock().is_some() || rt::sys::object_signals(self.h).a1 as u32 & sg::READABLE != 0
    }

    fn notify(&self) {
        if let Some(s) = self.stream.upgrade() {
            s.changed(false);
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

impl Side {
    pub(crate) fn reference(self: &Arc<Self>) -> SideRef {
        SideRef {
            side: Arc::downgrade(self),
            h: self.h,
        }
    }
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

/// What reading the side channel's front gave.
enum Read {
    Message(SideMsg<Bundle>),
    /// Something that is no side message, read and dropped with its handles.
    Dropped,
    Empty,
}

impl RecvW<'_> {
    fn read_front(&mut self) -> Result<Read, c_int> {
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve_exact(SIDE_HEADER + SIDE_BYTES_MAX)
            .map_err(|_| ENOMEM)?;
        buf.resize(SIDE_HEADER + SIDE_BYTES_MAX, 0);
        let mut hs = [0u64; 4];
        let r = rt::sys::channel_read(
            self.side.h,
            buf.as_mut_ptr(),
            buf.len(),
            hs.as_mut_ptr(),
            hs.len(),
        );
        match Status::from_code(r.status) {
            Some(Status::Ok) => {
                let nh = r.a2.min(hs.len());
                let msg = rights::decode_side(&buf[..r.a1.min(buf.len())]).filter(|_| nh == 1);
                match msg {
                    Some((offset, bytes)) => Ok(Read::Message(SideMsg {
                        offset,
                        bytes: bytes.to_vec(),
                        rights: Bundle(hs[0]),
                    })),
                    None => {
                        for &h in &hs[..nh] {
                            rt::sys::handle_close(h);
                        }
                        Ok(Read::Dropped)
                    }
                }
            }
            Some(Status::ShouldWait | Status::PeerClosed) => Ok(Read::Empty),
            Some(Status::BufferTooSmall) => {
                // (larger than a side message can be: read whole and dropped, or it would stay at the front for ever)
                let mut all = [0u64; rt::abi::limits::MAX_MSG_HANDLES];
                if crate::unix::take_record_whole(self.side.h, &mut all) {
                    Ok(Read::Dropped)
                } else {
                    Err(ENOMEM)
                }
            }
            _ => Err(EIO),
        }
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

    fn front(&mut self) -> Result<Front<Bundle>, c_int> {
        loop {
            let mut head = [0u8; SIDE_HEADER];
            let r = rt::sys::channel_peek(self.side.h, head.as_mut_ptr(), head.len());
            match Status::from_code(r.status) {
                Some(Status::Ok) => {
                    if let Some((offset, n)) =
                        rights::decode_side_header(&head[..r.a1.min(SIDE_HEADER)])
                    {
                        if r.a1 == SIDE_HEADER + n && r.a2 == 1 {
                            return Ok(Front::Offset(offset));
                        }
                    }
                    // (a message that is no side message is junk, since anything may be written to a channel one was given: it is read and dropped. Another reader may have dropped it
                    // already, and what is at the front now is read instead: if that is a side message, it is not lost, it is what this look found)
                    match self.read_front()? {
                        Read::Message(m) => return Ok(Front::Taken(m)),
                        Read::Dropped => {}
                        Read::Empty => return Ok(Front::None),
                    }
                }
                Some(Status::ShouldWait | Status::PeerClosed) => return Ok(Front::None),
                _ => return Err(EIO),
            }
        }
    }

    fn front_bytes(&mut self) -> Result<Vec<u8>, c_int> {
        let mut buf: Vec<u8> = Vec::new();
        buf.try_reserve_exact(SIDE_HEADER + SIDE_BYTES_MAX)
            .map_err(|_| ENOMEM)?;
        buf.resize(SIDE_HEADER + SIDE_BYTES_MAX, 0);
        let r = rt::sys::channel_peek(self.side.h, buf.as_mut_ptr(), buf.len());
        if r.status != 0 || r.a1 > buf.len() {
            // (another reader took it meanwhile)
            return Ok(Vec::new());
        }
        Ok(rights::decode_side(&buf[..r.a1]).map_or_else(Vec::new, |(_, b)| b.to_vec()))
    }

    fn take(&mut self) -> Result<Option<SideMsg<Bundle>>, c_int> {
        loop {
            match self.read_front()? {
                Read::Message(m) => return Ok(Some(m)),
                Read::Dropped => {}
                Read::Empty => return Ok(None),
            }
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

    fn room(&self) -> usize {
        self.total - self.done
    }

    fn socket_read(&mut self, max: usize, peek: bool) -> Result<usize, c_int> {
        let n = max
            .min(self.total - self.done)
            .min(rt::abi::limits::SOCKET_IO_MAX);
        let window = crate::sig::iov_window(self.iov, self.done, n)?;
        let flags = if peek {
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
        let (r, kept) = {
            let mut held = side.st.lock();
            let r = rights::recv(&mut w, &mut held, peek);
            (r, held.is_some())
        };
        done = w.done;
        if kept && matches!(r, Ok(Got::Data { .. })) {
            // (what is left of a message is readable, and no signal says so)
            side.notify();
        }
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
                // (the socket's own signals, and the side channel's: a message may be all that wakes it)
                let own = (sock, sg::READABLE | sg::PEER_CLOSED | sg::WRITE_CLOSED);
                let sidew = (side_ref.h, sg::READABLE);
                let w = match gate.shut_rd_binding() {
                    Some(b) => {
                        crate::sig::wait_any(&[own, sidew, b], deadline, deadline == u64::MAX)
                    }
                    None => crate::sig::wait_any(&[own, sidew], deadline, deadline == u64::MAX),
                };
                match w {
                    crate::sig::Wait::Interrupted => {
                        return if done > 0 { Ok(done) } else { Err(EINTR) }
                    }
                    crate::sig::Wait::NoRoom => {
                        return if done > 0 { Ok(done) } else { Err(ENOMEM) }
                    }
                    crate::sig::Wait::Timeout => {
                        return if done > 0 { Ok(done) } else { Err(EAGAIN) }
                    }
                    crate::sig::Wait::Ready(_) => {}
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
    let r = match recv(
        &side,
        sock,
        iov,
        fl.peek,
        fl.waitall && !fl.peek,
        gate,
        &mut got,
    ) {
        Ok(n) => n as isize,
        Err(e) => {
            errno::set(e);
            -1
        }
    };
    Some((r, got))
}

/// What is queued to read beside the socket's bytes: the front side message's bytes and what is left of one taken.
pub(crate) fn extra_queued(side: &Side) -> u64 {
    let held = side
        .st
        .lock()
        .as_ref()
        .map_or(0, |h| (h.bytes.len() - h.at) as u64);
    let mut head = [0u8; SIDE_HEADER];
    let r = rt::sys::channel_peek(side.h, head.as_mut_ptr(), head.len());
    let front = if r.status == 0 {
        rights::decode_side_header(&head[..r.a1.min(SIDE_HEADER)]).map_or(0, |(_, n)| n as u64)
    } else {
        0
    };
    held + front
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
