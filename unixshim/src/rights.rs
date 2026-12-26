//! `SCM_RIGHTS` over AF_UNIX (SKT8, OD392, OD408; S9-SPEC 9.2): the decisions of passing descriptors, with no machine under them.
//!
//! * **What is sent** is one descriptor bundle (DSC2): a channel that holds the records and handles of every descriptor, so up to [`SCM_MAX_FD`] descriptors are **one** handle.
//! * **Message sockets** (datagram, sequenced packet): the bundle's handle rides in the record's own message. Nothing here.
//! * **Streams**: the bytes sent with rights travel **in the side channel's message, with the rights**: `{offset, bytes (at most [`SIDE_BYTES_MAX`]), bundle}`, where `offset` is
//!   the bytes the sender had queued in the socket when it sent ([`send`]). One `channel_write` sends both or neither. [`recv`] is the receiver: it reads this end's counts, then
//!   looks at the front of the side channel, and reads the socket only up to the front's offset, so a message queued meanwhile is never read past.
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

/// A side message taken from the queue.
pub struct Side<R> {
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub rights: R,
}

/// What the receiver needs of the machine: this end's socket, the side channel's queue, and the caller's buffers.
pub trait RecvWire {
    type R;
    /// Signals first, then the SOCKET topic.
    fn counts(&mut self) -> Result<Counts, i32>;
    /// The side channel's front message: its offset, left queued (`channel_read` with PEEK). Anything that is no side message is dropped from the queue and looked past; if that
    /// meant reading what another reader had dropped first and the front was a side message by then, that message is given back (`Front::Taken`) and not lost.
    fn front(&mut self) -> Result<Front<Self::R>, i32>;
    /// The bytes of the front message, left queued (for `MSG_PEEK`).
    fn front_bytes(&mut self) -> Result<Vec<u8>, i32>;
    /// Take the front message (`None`: another reader took it first).
    fn take(&mut self) -> Result<Option<Side<Self::R>>, i32>;
    /// Copy `bytes` into the caller's buffers after what is there: how many fit.
    fn put(&mut self, bytes: &[u8]) -> Result<usize, i32>;
    /// Room left in the caller's buffers.
    fn room(&self) -> usize;
    /// Read at most `max` bytes of the socket into the caller's buffers (`peek`: leave them queued). `Ok(0)`: the stream is over; `Err(EAGAIN)`: none can be taken now.
    fn socket_read(&mut self, max: usize, peek: bool) -> Result<usize, i32>;
}

/// What looking at the side channel's front found.
pub enum Front<R> {
    None,
    Offset(u64),
    /// A side message that the look itself took out of the queue.
    Taken(Side<R>),
}

/// A side message taken, and what of it was given: the description keeps it (in this process) until its bytes are all given.
pub struct Held<R> {
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub at: usize,
    pub rights: Option<R>,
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
}

/// The most times one call looks again from the start because another reader got there first (each is another reader's progress; the bound only keeps a bug from spinning).
const PASSES: usize = 64;
/// The most junk messages one call drops (a side channel holds far fewer: the bound only keeps a bug from spinning).
const DROPS: usize = 1 << 16;

/// One receive, without waiting. See the module's description and the ticket's step list: (1) the counts, (2) a peek of the side channel, (3) a message that is due (its offset
/// at or before `read`) is taken and its bytes and rights given, (4) otherwise the socket is read, at most up to the message's offset (or, with none, to `written` as read in
/// step 1), so a message queued between the steps is never read past. A call gives bytes **either** of the socket **or** of one side message, never both: a short read before
/// the rights. `held` is what a message that was taken and not given out is (a remnant of its bytes, or a message another reader's take gave this one that is not due).
pub fn recv<W: RecvWire>(
    w: &mut W,
    held: &mut Option<Held<W::R>>,
    peek: bool,
) -> Result<Got<W::R>, i32> {
    if w.room() == 0 {
        return Ok(Got::Data {
            n: 0,
            rights: Delivered::None,
        });
    }
    // (a message dropped as junk is a pass that was made for nothing of another reader's: it is not counted, and what a hostile sender can queue is bounded by the channel)
    let mut passes = 0usize;
    let mut drops = 0usize;
    while passes < PASSES && drops < DROPS {
        passes += 1;
        // 1. the counts
        let c = w.counts()?;
        // 2. the next message: a held one precedes the queue
        let next = match held.as_ref() {
            Some(h) => Some(h.offset),
            None => match w.front()? {
                Front::None => None,
                Front::Offset(o) => Some(o),
                Front::Taken(s) => {
                    // (it is kept as a message taken and not given: the next pass decides whether it is due)
                    *held = Some(Held {
                        offset: s.offset,
                        bytes: s.bytes,
                        at: 0,
                        rights: Some(s.rights),
                    });
                    passes -= 1;
                    drops += 1;
                    continue;
                }
            },
        };
        let Some(offset) = next else {
            // no message: the socket, up to what was written when its counts were read
            let limit = c.written.saturating_sub(c.read);
            if limit == 0 {
                return Ok(if c.eof { Got::Eof } else { Got::Block });
            }
            match socket(w, limit, peek)? {
                Some(got) => return Ok(got),
                None => continue,
            }
        };
        if offset > c.written {
            // (an honest sender read its `peer_written` before it queued the message, and this peek came after the counts: the counts are read again, and an offset beyond what
            // was ever written is a message no honest sender made: it is dropped with its rights, so that it blocks no read and keeps no poll set spinning)
            let c2 = w.counts()?;
            if offset > c2.written {
                if held.as_ref().is_some_and(|h| h.offset == offset) {
                    *held = None;
                } else if let Some(s) = w.take()? {
                    if s.offset != offset {
                        // (another message was in front by now: it is kept)
                        *held = Some(Held {
                            offset: s.offset,
                            bytes: s.bytes,
                            at: 0,
                            rights: Some(s.rights),
                        });
                    }
                }
                passes -= 1;
                drops += 1;
                continue;
            }
        }
        if offset > c.read {
            // 4. not due: the socket, up to the message
            let limit = c.written.min(offset).saturating_sub(c.read);
            if limit == 0 {
                // (the counts are older than the message: look again)
                continue;
            }
            match socket(w, limit, peek)? {
                Some(got) => return Ok(got),
                None => continue,
            }
        }
        // 3. due
        if peek {
            let (n, rights) = match held.as_ref() {
                Some(h) => (w.put(&h.bytes[h.at..])?, h.rights.is_some()),
                None => {
                    let b = w.front_bytes()?;
                    if b.is_empty() {
                        // (taken by another reader since the look: look again)
                        continue;
                    }
                    (w.put(&b)?, true)
                }
            };
            return Ok(Got::Data {
                n,
                rights: if rights {
                    Delivered::Pending
                } else {
                    Delivered::None
                },
            });
        }
        let mut m = match held.take() {
            Some(h) => h,
            None => match w.take()? {
                Some(s) => Held {
                    offset: s.offset,
                    bytes: s.bytes,
                    at: 0,
                    rights: Some(s.rights),
                },
                // (another reader took it: look again)
                None => continue,
            },
        };
        if m.offset > c.read {
            // (the front was another message by the time this one took it, and it is not due: it is kept, and the reads go up to it)
            *held = Some(m);
            continue;
        }
        let n = match w.put(&m.bytes[m.at..]) {
            Ok(n) => n,
            Err(e) => {
                // (a copy that failed gives nothing: the message stays, whole, for the next call)
                *held = Some(m);
                return Err(e);
            }
        };
        m.at += n;
        let rights = match m.rights.take() {
            Some(r) => Delivered::Taken(r),
            None => Delivered::None,
        };
        if m.at < m.bytes.len() {
            *held = Some(m);
        }
        return Ok(Got::Data { n, rights });
    }
    Err(EIO)
}

/// Read the socket for [`recv`]: `Some` for bytes (or the end), `None` to look again (what was counted went to another reader).
fn socket<W: RecvWire>(w: &mut W, limit: u64, peek: bool) -> Result<Option<Got<W::R>>, i32> {
    let max = usize::try_from(limit).unwrap_or(usize::MAX);
    match w.socket_read(max, peek) {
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
