//! `SCM_RIGHTS` over AF_UNIX (SKT8, OD392, OD408; S9-SPEC 9.2): the decisions of passing descriptors, with no machine under them.
//!
//! * **What is sent** is one descriptor bundle (DSC2): a channel that holds the records and handles of every descriptor, so up to [`SCM_MAX_FD`] descriptors are **one** handle.
//! * **Message sockets** (datagram, sequenced packet): the bundle's handle rides in the record's own message. Nothing here.
//! * **Streams**: the bytes sent with rights travel **in the side channel's message, with the rights**: `{offset, bytes (at most [`SIDE_BYTES_MAX`]), bundle}`, where `offset` is
//!   the bytes the sender had queued in the socket when it sent ([`send`]). One `channel_write` sends both or neither. [`recv`] is the receiver: it reads this end's counts, then
//!   looks at the front of the side channel, and reads the socket only up to the front's offset, so a message queued meanwhile is never read past. A call whose buffer is smaller than
//!   the message takes a **prefix** of it from the kernel's queue (D33) and the rest stays there, first, for whichever holder reads next.
//! * **Control messages** (`struct cmsghdr`): [`parse_control`] reads the ones a `sendmsg` carries, [`plan_control`] and [`write_control`] make the one a `recvmsg` gives.
//!
//! The two directions are written against [`SendWire`] and [`RecvWire`], so that the library's calls and a model (`tests/rights.rs`) run the same code.
use crate::errno::{EAGAIN, EINVAL, ENOMEM};

const EIO: i32 = 5;
use alloc::vec::Vec;

/// Linux's `SCM_MAX_FD`: the most descriptors one message carries.
pub const SCM_MAX_FD: usize = 253;
pub const SOL_SOCKET: i32 = 1;
pub const SCM_RIGHTS: i32 = 1;
pub const SCM_CREDENTIALS: i32 = 2;
/// `sizeof(struct cmsghdr)` on LP64.
pub const CMSG_HDR: usize = 16;

/// The most bytes a side message carries beside its rights (the rest of a longer write goes to the socket, after it).
pub const SIDE_BYTES_MAX: usize = 32 * 1024;
/// `{version: u32, nbytes: u32, offset: u64}`.
pub const SIDE_HEADER: usize = 16;
pub const SIDE_VERSION: u32 = 1;

const fn align8(n: usize) -> usize {
    (n + 7) & !7
}

// ---------------------------------------------------------------------------------------------------------- control messages

/// The descriptor numbers of the `SCM_RIGHTS` messages in `ctl` (the control buffer of a `sendmsg`), in order. Linux's `__scm_send`: a message of another level is skipped, one of
/// `SOL_SOCKET` that is not `SCM_RIGHTS` is `EINVAL` (`SCM_CREDENTIALS` too, until the process server vouches for a sender, SGN6), so is a length that is wrong or a count
/// past [`SCM_MAX_FD`].
pub fn parse_control(ctl: &[u8]) -> Result<Vec<i32>, i32> {
    let mut fds: Vec<i32> = Vec::new();
    let mut at = 0usize;
    while at + CMSG_HDR <= ctl.len() {
        let len = u64::from_ne_bytes(ctl[at..at + 8].try_into().map_err(|_| EINVAL)?) as usize;
        let level = i32::from_ne_bytes(ctl[at + 8..at + 12].try_into().map_err(|_| EINVAL)?);
        let kind = i32::from_ne_bytes(ctl[at + 12..at + 16].try_into().map_err(|_| EINVAL)?);
        if len < CMSG_HDR || len > ctl.len() - at {
            return Err(EINVAL);
        }
        if level == SOL_SOCKET {
            if kind != SCM_RIGHTS {
                return Err(EINVAL);
            }
            let data = &ctl[at + CMSG_HDR..at + len];
            if !data.len().is_multiple_of(4) || fds.len() + data.len() / 4 > SCM_MAX_FD {
                return Err(EINVAL);
            }
            if fds.try_reserve(data.len() / 4).is_err() {
                return Err(ENOMEM);
            }
            let (words, _) = data.as_chunks::<4>();
            for c in words {
                fds.push(i32::from_ne_bytes(*c));
            }
        }
        at += align8(len);
    }
    Ok(fds)
}

/// What a `recvmsg` with `room` bytes of control buffer does with `have` descriptors that arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControlPlan {
    /// How many descriptors are installed (the rest are closed).
    pub fit: usize,
    /// The bytes of the buffer used: the new `msg_controllen`.
    pub used: usize,
    /// `MSG_CTRUNC`: some descriptors (or all) did not fit.
    pub truncated: bool,
}

/// Linux's `scm_detach_fds`: `(room - sizeof(cmsghdr)) / sizeof(int)` descriptors fit; none fit, or too few, is `MSG_CTRUNC`.
pub fn plan_control(room: usize, have: usize) -> ControlPlan {
    if have == 0 {
        return ControlPlan {
            fit: 0,
            used: 0,
            truncated: false,
        };
    }
    let fit = if room > CMSG_HDR {
        ((room - CMSG_HDR) / 4).min(have)
    } else {
        0
    };
    ControlPlan {
        fit,
        used: if fit == 0 {
            0
        } else {
            align8(CMSG_HDR + 4 * fit).min(room)
        },
        truncated: fit < have,
    }
}

/// The `SCM_RIGHTS` message of `fds`, into the start of `out` (which has room for it: [`plan_control`]).
pub fn write_control(out: &mut [u8], fds: &[i32]) {
    let len = CMSG_HDR + 4 * fds.len();
    out[..8].copy_from_slice(&(len as u64).to_ne_bytes());
    out[8..12].copy_from_slice(&SOL_SOCKET.to_ne_bytes());
    out[12..16].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
    for (i, fd) in fds.iter().enumerate() {
        out[CMSG_HDR + 4 * i..CMSG_HDR + 4 * i + 4].copy_from_slice(&fd.to_ne_bytes());
    }
    // (the padding of the message's last int to its 8: zero)
    let end = align8(len).min(out.len());
    for b in &mut out[len..end] {
        *b = 0;
    }
}

// ---------------------------------------------------------------------------------------------------------- the side message

/// The side message's bytes: its header and `bytes` (at most [`SIDE_BYTES_MAX`]).
pub fn encode_side(offset: u64, bytes: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&SIDE_VERSION.to_ne_bytes());
    out.extend_from_slice(&(bytes.len() as u32).to_ne_bytes());
    out.extend_from_slice(&offset.to_ne_bytes());
    out.extend_from_slice(bytes);
}

/// The header of a side message: `(offset, nbytes)`. `None` for anything the sender would not have written (a message of the wrong version, or whose bytes are not all there).
/// A holder of the node's write end can write anything to a channel it was given, so the reader trusts none of it.
pub fn decode_side_header(b: &[u8]) -> Option<(u64, usize)> {
    if b.len() < SIDE_HEADER {
        return None;
    }
    let version = u32::from_ne_bytes(b[0..4].try_into().ok()?);
    let n = u32::from_ne_bytes(b[4..8].try_into().ok()?) as usize;
    let offset = u64::from_ne_bytes(b[8..16].try_into().ok()?);
    (version == SIDE_VERSION && n > 0 && n <= SIDE_BYTES_MAX).then_some((offset, n))
}

/// A whole side message: `(offset, bytes)`; `None` unless its length is the header's and what the header says.
pub fn decode_side(b: &[u8]) -> Option<(u64, &[u8])> {
    let (offset, n) = decode_side_header(b)?;
    (b.len() == SIDE_HEADER + n).then(|| (offset, &b[SIDE_HEADER..]))
}

// ---------------------------------------------------------------------------------------------------------- the sender

/// What the sender needs of the machine. `R` is the rights (the bundle's channel end): a value that closes what it holds when dropped.
pub trait SendWire {
    type R;
    /// The bytes this end has ever queued to its peer's end (`peer_written` of the SOCKET topic).
    fn peer_written(&mut self) -> Result<u64, i32>;
    /// One `channel_write` of the side message with the rights: both or neither. `Err((errno, rights))` hands the rights back (`EAGAIN`: the side channel is full).
    fn queue(&mut self, side: &[u8], rights: Self::R) -> Result<(), (i32, Self::R)>;
}

/// Send `bytes` (the first at most [`SIDE_BYTES_MAX`] of a write) with `rights`. The caller holds the description's **send lock**, so that the offset is the socket's count
/// at the moment the message is queued as far as this description's own writers go; another process's write may come between, and the rights then reach the receiver a little
/// late (never early, never lost, never twice).
pub fn send<W: SendWire>(w: &mut W, bytes: &[u8], rights: W::R) -> Result<usize, (i32, W::R)> {
    debug_assert!(!bytes.is_empty() && bytes.len() <= SIDE_BYTES_MAX);
    let offset = match w.peer_written() {
        Ok(o) => o,
        Err(e) => return Err((e, rights)),
    };
    let mut msg = Vec::new();
    if msg.try_reserve_exact(SIDE_HEADER + bytes.len()).is_err() {
        return Err((ENOMEM, rights));
    }
    encode_side(offset, bytes, &mut msg);
    w.queue(&msg, rights).map(|()| bytes.len())
}

// ---------------------------------------------------------------------------------------------------------- the receiver

/// This end's counts, read in one look at the SOCKET topic, and whether the stream was over **before** it was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
    /// The bytes ever queued to this end by its peer's writes.
    pub written: u64,
    /// The bytes ever taken from this end by reads.
    pub read: u64,
    /// The peer shut its write side or is gone, as the end's signals said just before `written` and `read` were read.
    pub eof: bool,
}

/// What the receiver needs of the machine: this end's socket, the side channel's queue, and the caller's buffers.
///
/// The side channel is the kernel's queue and **stays the only place a side message is** (D33): a read of a call's buffer takes a **prefix** of the front message (`channel_read` with
/// PARTIAL) and the rest stays queued, first, with no rights, so every holder of the description sees one state. The kernel tells a front message that was partly read from one that was not
/// by its **token** (the bytes already delivered are in it): the receiver never guesses it from the bytes.
pub trait RecvWire {
    type R;
    /// Signals first, then the SOCKET topic.
    fn counts(&mut self) -> Result<Counts, i32>;
    /// The side channel's front message, left queued (`channel_read` with PEEK and PARTIAL, of [`SIDE_HEADER`] bytes), classified: see [`Front`].
    fn front(&mut self) -> Result<Front, i32>;
    /// The bytes of the front message after its first `skip`, at most `max`, left queued, if the front is still the message `token` names (`None`: another reader took it or a part of it).
    fn front_bytes(&mut self, token: u64, skip: usize, max: usize) -> Result<Option<Vec<u8>>, i32>;
    /// Take the first `upto` bytes of the front message `token` names (all of it, when it has no more), with its rights when `rights` (a side message the sender made: exactly one
    /// bundle). `None`: it is not the front any more (nothing changed). What is left stays queued.
    fn consume(
        &mut self,
        token: u64,
        upto: usize,
        rights: bool,
    ) -> Result<Option<Option<Self::R>>, i32>;
    /// Take the whole front message `token` names, which is no side message, and close what it carries. `false`: it is not the front any more.
    fn discard(&mut self, token: u64, size: usize, handles: usize) -> Result<bool, i32>;
    /// Copy `bytes` into the caller's buffers after what is there: how many fit.
    fn put(&mut self, bytes: &[u8]) -> Result<usize, i32>;
    /// The last `n` bytes [`put`](RecvWire::put) gave are not the call's (the message was taken by another reader first): they are forgotten.
    fn rewind(&mut self, n: usize);
    /// Room left in the caller's buffers.
    fn room(&self) -> usize;
    /// Read at most `max` bytes of the socket into the caller's buffers (`peek`: leave them queued), **up to** stream position `upto` (D35, `socket_read_flags::UPTO`: counted from the
    /// socket's first byte, as `Counts` are): the bytes of the stream before it and no byte at or after it, whoever else has read since the counts were read. `Ok(0)`: nothing was taken
    /// (the stream is over, or the socket has been read up to `upto` already: either way the counts are read again); `Err(EAGAIN)`: none can be taken now.
    fn socket_read(&mut self, max: usize, peek: bool, upto: u64) -> Result<usize, i32>;
}

/// What looking at the side channel's front found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Front {
    /// Nothing is queued (or nothing a read could take).
    None,
    /// Another reader's read of a prefix holds a message of the side channel, between its take and its commit (one call of the kernel's, which never waits for anything): this
    /// reader does not look past it (the bytes of the stream that follow the message must not be returned before the rest of it), so the call waits for the end's PREFIX_FREE.
    Busy,
    /// What is left of a side message a read took the first part of: bytes only, and **due** (it was when its first part was taken).
    Cont { token: u64 },
    /// A side message no read has touched, well formed (the version, the length the header says, exactly one handle): its offset.
    Fresh {
        token: u64,
        offset: u64,
        size: usize,
    },
    /// Anything else, since anything may be written to a channel one was given: dropped with what it carries.
    Junk {
        token: u64,
        size: usize,
        handles: usize,
    },
}

/// What a peek of the side channel's front found, as the receiver classifies it: `head` is the first [`SIDE_HEADER`] bytes (or all there are), `size` the bytes the message still has,
/// `handles` its handle count, `partly_read` what the kernel says of it (some of its bytes were taken by a read of a prefix: **only the kernel says so**, never the bytes).
pub fn classify(head: &[u8], size: usize, handles: usize, partly_read: bool, token: u64) -> Front {
    if partly_read {
        return Front::Cont { token };
    }
    if let Some((offset, n)) = decode_side_header(&head[..head.len().min(size).min(SIDE_HEADER)]) {
        if size == SIDE_HEADER + n && handles == 1 {
            return Front::Fresh {
                token,
                offset,
                size,
            };
        }
    }
    Front::Junk {
        token,
        size,
        handles,
    }
}

/// Where the rights of a receive are.
pub enum Delivered<R> {
    /// None were due.
    None,
    /// Taken: the call gives them (its caller installs them, or closes them).
    Taken(R),
    /// A `MSG_PEEK` met them: they stay queued, and the call says they were cut (`MSG_CTRUNC`).
    Pending,
}

pub enum Got<R> {
    /// `n` bytes were put in the caller's buffers; the rights, if the message that gave them had any.
    Data { n: usize, rights: Delivered<R> },
    /// The stream is over.
    Eof,
    /// Nothing can be given now: the caller waits for the socket's READABLE (or its end) or the side channel's READABLE.
    Block,
    /// Another reader holds a message of the side channel (see [`Front::Busy`]): the caller waits for the side channel's PREFIX_FREE, which is up when no read of a prefix holds one, and
    /// calls again. Not for the socket's signals: its bytes may be there, and must not be read yet.
    BlockSide,
}

/// The most junk messages one call drops (a side channel holds far fewer: the bound only keeps a bug from spinning).
const DROPS: usize = 1 << 16;

/// One receive, without waiting. (1) the counts, (2) a peek of the side channel's front, (3) a front that is due (a part of a message already taken, or one whose offset is at or before
/// `read`) gives its bytes: they are copied to the caller's buffers **first** (a bad buffer leaves everything queued), then the first of them are taken from the queue, with the rights if
/// they are the message's first, and another reader that took them meanwhile makes this call forget its copy and look again; (4) otherwise the socket is read, at most up to the
/// message's offset (or, with none, to `written` as read in step 1), so a message queued between the steps is never read past. A call gives bytes **either** of the socket **or** of one
/// side message, never both: a short read before the rights.
pub fn recv<W: RecvWire>(w: &mut W, peek: bool) -> Result<Got<W::R>, i32> {
    if w.room() == 0 {
        return Ok(Got::Data {
            n: 0,
            rights: Delivered::None,
        });
    }
    // The loop looks again from the start only after (a) a read of the socket that took 0 bytes because the socket had been read as far as this call's bound (`Ok(0)`), (b) a take of
    // the side channel's front that found it taken or changed by another reader, or (c) a junk message dropped. (a) and (b) each mean that **another holder's call advanced the shared
    // state** (the socket's read count, or a message's token) since this call's counts: this call changes nothing before it looks again, so what it does is never a retry of its own
    // that waits for something (CONCURRENCY rule 1: nothing is waited for, nothing is repeated for a time), and the loop ends as soon as the other holders stop advancing the same
    // bytes (it is as lock-free as a compare-and-swap loop: it is held up only by another's progress, and each pass is a fresh look, so it takes the then-current state). (c) is bounded
    // by `DROPS`: the only way this call ends in `EIO` other than a failure of the wire itself is a side channel that held more than `DROPS` junk messages, which no honest sender
    // makes and a channel cannot hold.
    let mut drops = 0usize;
    while drops < DROPS {
        // 1. the counts
        let c = w.counts()?;
        // 2. the front
        let (token, offset, size, fresh) = match w.front()? {
            Front::Busy => return Ok(Got::BlockSide),
            Front::None => {
                // no message: the socket, up to what was written when its counts were read
                let limit = c.written.saturating_sub(c.read);
                if limit == 0 {
                    return Ok(if c.eof { Got::Eof } else { Got::Block });
                }
                match socket(w, limit, peek, c.written)? {
                    Some(got) => return Ok(got),
                    None => continue,
                }
            }
            Front::Junk {
                token,
                size,
                handles,
            } => {
                w.discard(token, size, handles)?;
                drops += 1;
                continue;
            }
            Front::Cont { token } => (token, 0, 0, false),
            Front::Fresh {
                token,
                offset,
                size,
            } => (token, offset, size, true),
        };
        if fresh && offset > c.written {
            // (an honest sender read its `peer_written` before it queued the message, and this peek came after the counts: the counts are read again, and an offset beyond what
            // was ever written is a message no honest sender made: it is dropped with its rights, so that it blocks no read and keeps no poll set spinning)
            let c2 = w.counts()?;
            if offset > c2.written {
                w.discard(token, size, 1)?;
                drops += 1;
                continue;
            }
        }
        if fresh && offset > c.read {
            // 4. not due: the socket, up to the message
            let limit = c.written.min(offset).saturating_sub(c.read);
            if limit == 0 {
                // (the counts are older than the message: look again)
                continue;
            }
            match socket(w, limit, peek, c.written.min(offset))? {
                Some(got) => return Ok(got),
                None => continue,
            }
        }
        // 3. due: its bytes, copied to the caller first
        let skip = if fresh { SIDE_HEADER } else { 0 };
        let want = w.room().min(SIDE_BYTES_MAX);
        let Some(bytes) = w.front_bytes(token, skip, want)? else {
            // (another reader took it or a part of it since the look: look again)
            continue;
        };
        if bytes.is_empty() {
            continue;
        }
        let n = w.put(&bytes)?;
        if peek {
            return Ok(Got::Data {
                n,
                rights: if fresh {
                    Delivered::Pending
                } else {
                    Delivered::None
                },
            });
        }
        if n == 0 {
            continue;
        }
        match w.consume(token, skip + n, fresh)? {
            Some(rights) => {
                return Ok(Got::Data {
                    n,
                    rights: match rights {
                        Some(r) => Delivered::Taken(r),
                        None => Delivered::None,
                    },
                })
            }
            None => {
                // (another reader took the same bytes first: they are its, and this call's copy of them is forgotten)
                w.rewind(n);
            }
        }
    }
    Err(EIO)
}

/// Read the socket for [`recv`]: `Some` for bytes (or the end), `None` to look again (what was counted went to another reader).
fn socket<W: RecvWire>(
    w: &mut W,
    limit: u64,
    peek: bool,
    upto: u64,
) -> Result<Option<Got<W::R>>, i32> {
    let max = usize::try_from(limit).unwrap_or(usize::MAX);
    match w.socket_read(max, peek, upto) {
        Ok(0) => Ok(None),
        Ok(n) => Ok(Some(Got::Data {
            n,
            rights: Delivered::None,
        })),
        // (another reader holds the pages out: wait for what it leaves)
        Err(e) if e == EAGAIN => Ok(Some(Got::Block)),
        Err(e) => Err(e),
    }
}
