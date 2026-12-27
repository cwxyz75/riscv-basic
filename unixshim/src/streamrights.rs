//! A stream's rights in its socket, the one-queue rule (OQ3, OD464, OD466; S9-SPEC amendment 2026-12-26 (fifth)): what a sender and a receiver of an AF_UNIX stream do with
//! rights, with no machine under them.
//!
//! The kernel's socket end holds, beside its bytes, a ring of **rights records** `{position, span, one handle}`. This module is that rule twice:
//!
//! * [`Model`] is the rule as data, the reference a test runs random walks against (and the one a kernel model is checked against): the stream's counts and its records.
//!   * a **send** queues its bytes and one record, or nothing; at least one byte; a short write keeps the record with the bytes it took (its span is those bytes); a ring of
//!     [`RECORDS_MAX`] records that is full refuses the write (`EAGAIN`, nothing queued, the handle still the sender's);
//!   * a **receive** takes the record with the read that takes its first byte, **ends at the end of that record's span** (so it takes one record and never goes into later bytes), and
//!     a read that ends before a record's first byte does not take the record;
//!   * a **peek** moves nothing and returns a duplicate of the record's handle where the handle allows it ([`Bundle::duplicate`]), or says it could not ([`RightsOut::Cut`]).
//! * [`send`] and [`recv`] are what libc decides on top of the kernel's two calls ([`Wire`], and [`ReadWire`] for the read: libc's reads into a vector of segments, so it implements that alone and sends with `socket_writev`'s own vector): when to ask for the handle, what the control buffer's room makes of it
//!   ([`crate::rights::plan_control`]), `MSG_CTRUNC`, and the end of `MSG_WAITALL` ([`waitall_continues`]).
//!
//! A receive that asks for no rights (`read`, `recv` with no control and no `MSG_WAITALL`) leaves the kernel to close them, as Linux's `read()` drops descriptors.
use crate::errno::{EAGAIN, EINVAL, EMFILE, EPIPE};
use crate::rights::{plan_control, ControlPlan};
use alloc::collections::VecDeque;

/// The records one end's ring holds (`abi::limits::SOCKET_RIGHTS_MAX`).
pub const RECORDS_MAX: usize = abi::limits::SOCKET_RIGHTS_MAX;

/// What a record carries: one bundle (DSC2), a channel that holds the descriptors' records and handles.
pub trait Bundle: Sized {
    /// How many descriptors the bundle holds.
    fn descriptors(&self) -> usize;
    /// An independent copy (a peek's) and whether some descriptors were left out of it (a handle in the bundle without DUPLICATE is skipped: `MSG_CTRUNC`), or `None` if the
    /// bundle's own handle may not be duplicated or the copy failed.
    fn duplicate(&self) -> Option<(Self, bool)>;
}

/// What a read of the socket says of the record it met.
#[derive(Debug, PartialEq, Eq)]
pub enum RightsOut<H> {
    /// The read took no record's first byte (or did not ask).
    None,
    /// The read took the record: the handle is the caller's.
    Taken(H),
    /// A peek met the record: a duplicate, which the caller owns, and whether some descriptors were skipped in it (`MSG_CTRUNC`); the record stays queued.
    Dup(H, bool),
    /// A peek met a record whose handle could not be duplicated: nothing moves, and the call says `MSG_CTRUNC`.
    Cut,
}

/// A read's answer: the bytes put in the caller's buffer and the rights.
#[derive(Debug)]
pub struct ReadOut<H> {
    pub n: usize,
    pub rights: RightsOut<H>,
}

/// The kernel's read of a stream end that holds rights records: one `socket_readv`.
pub trait ReadWire {
    type H: Bundle;
    /// Where a read puts its bytes: a byte slice for a model, a vector of the caller's segments for libc (the kernel scatters the read over them).
    type Out: ?Sized;
    /// `socket_readv` into `out`; `ask` is the flag RIGHTS. `Ok` with `n == 0` is the end of the stream; `Err(EAGAIN)` nothing now; `Err(EMFILE)` the caller's table has no room for the handle
    /// (QUOTA, nothing taken).
    fn read(&mut self, out: &mut Self::Out, peek: bool, ask: bool)
        -> Result<ReadOut<Self::H>, i32>;
}

/// The kernel's two calls on a stream end that holds rights records.
pub trait Wire: ReadWire<Out = [u8]> {
    /// `socket_writev` with `rights`: how many bytes were queued (at least 1; the record is with them), or `Err((errno, rights))` with nothing queued and the handle returned.
    fn write(
        &mut self,
        bytes: &[u8],
        rights: Option<Self::H>,
    ) -> Result<usize, (i32, Option<Self::H>)>;
}

// ---------------------------------------------------------------------------------------------------------- the model

struct Rec<H> {
    pos: u64,
    span: usize,
    h: H,
}

/// One direction of a stream: the bytes a sender queued and a reader has not taken, and the records among them. `room` is how many bytes it holds at most (a write that does not
/// fit is short).
pub struct Model<H> {
    bytes: VecDeque<u8>,
    recs: VecDeque<Rec<H>>,
    room: usize,
    /// The bytes ever queued.
    written: u64,
    /// The bytes ever taken (the stream position of the first queued byte).
    read: u64,
    closed: bool,
    /// The reader's handle table has no room for a handle (a read that asks for the record is `EMFILE`, QUOTA, and takes nothing).
    pub table_full: bool,
}

impl<H: Bundle> Model<H> {
    pub fn new(room: usize) -> Model<H> {
        Model {
            bytes: VecDeque::new(),
            recs: VecDeque::new(),
            room,
            written: 0,
            read: 0,
            closed: false,
            table_full: false,
        }
    }

    /// The writer is gone: a reader that has drained the queue sees the end.
    pub fn close(&mut self) {
        self.closed = true;
    }

    pub fn queued(&self) -> usize {
        self.bytes.len()
    }

    pub fn records(&self) -> usize {
        self.recs.len()
    }

    /// The bytes ever taken from the queue.
    pub fn taken(&self) -> u64 {
        self.read
    }

    fn put(&mut self, bytes: &[u8], rights: Option<H>) -> Result<usize, (i32, Option<H>)> {
        if rights.is_some() && bytes.is_empty() {
            // (a record is at a byte: a write of none is refused, and the handle stays the sender's)
            return Err((EINVAL, rights));
        }
        if self.closed {
            return Err((EPIPE, rights));
        }
        if rights.is_some() && self.recs.len() >= RECORDS_MAX {
            return Err((EAGAIN, rights));
        }
        let n = bytes.len().min(self.room - self.bytes.len());
        if n == 0 && !bytes.is_empty() {
            return Err((EAGAIN, rights));
        }
        self.bytes.extend(&bytes[..n]);
        if let Some(h) = rights {
            self.recs.push_back(Rec {
                pos: self.written,
                span: n,
                h,
            });
        }
        self.written += n as u64;
        Ok(n)
    }

    fn take(&mut self, out: &mut [u8], peek: bool, ask: bool) -> Result<ReadOut<H>, i32> {
        if out.is_empty() {
            return Ok(ReadOut {
                n: 0,
                rights: RightsOut::None,
            });
        }
        if self.bytes.is_empty() {
            return if self.closed {
                Ok(ReadOut {
                    n: 0,
                    rights: RightsOut::None,
                })
            } else {
                Err(EAGAIN)
            };
        }
        let mut n = out.len().min(self.bytes.len());
        let reach = self.read + n as u64;
        let mut hit = false;
        if let Some(r) = self.recs.front() {
            // (the record's first byte is among the read's: the read ends at the end of the record's span)
            let early = cfg!(feature = "fault-rights-early");
            if r.pos < reach || (early && r.pos == reach) {
                hit = true;
                let to_end = (r.pos + r.span as u64).saturating_sub(self.read) as usize;
                n = n.min(to_end);
            }
        }
        if hit && ask && self.table_full {
            // (room for the handle is reserved before anything is claimed: nothing was taken)
            return Err(EMFILE);
        }
        for (i, b) in self.bytes.iter().take(n).enumerate() {
            out[i] = *b;
        }
        let rights = if peek {
            match (hit, ask) {
                (true, true) => match self.recs.front().and_then(|r| r.h.duplicate()) {
                    Some((d, skipped)) => RightsOut::Dup(d, skipped),
                    None => RightsOut::Cut,
                },
                _ => RightsOut::None,
            }
        } else {
            self.bytes.drain(..n);
            self.read += n as u64;
            let rec = if hit { self.recs.pop_front() } else { None };
            match rec {
                Some(r) if ask => RightsOut::Taken(r.h),
                // (not asked: the handle is closed here, as Linux's `read()` drops descriptors)
                _ => RightsOut::None,
            }
        };
        Ok(ReadOut { n, rights })
    }
}

impl<H: Bundle> ReadWire for Model<H> {
    type H = H;
    type Out = [u8];

    fn read(&mut self, out: &mut [u8], peek: bool, ask: bool) -> Result<ReadOut<H>, i32> {
        self.take(out, peek, ask)
    }
}

impl<H: Bundle> Wire for Model<H> {
    fn write(&mut self, bytes: &[u8], rights: Option<H>) -> Result<usize, (i32, Option<H>)> {
        self.put(bytes, rights)
    }
}

// ---------------------------------------------------------------------------------------------------------- the sender

/// One `sendmsg` of `bytes` with `rights`: one `socket_writev`. `Ok(n)` bytes were queued, the record with them (a short write keeps it with the bytes taken: the caller sends the rest
/// as a write with **no** rights, and so never twice). `Err((errno, rights))`: nothing was queued; the handle is the caller's still (`EAGAIN`: the peer's ring is full, wait for
/// WRITABLE or fail a non-blocking call; `EINVAL`: rights need a byte).
pub fn send<W: Wire>(
    w: &mut W,
    bytes: &[u8],
    rights: Option<W::H>,
) -> Result<usize, (i32, Option<W::H>)> {
    if rights.is_some() && bytes.is_empty() {
        return Err((EINVAL, rights));
    }
    w.write(bytes, rights)
}

// ---------------------------------------------------------------------------------------------------------- the receiver

/// What a receive asks of the socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ask {
    pub peek: bool,
    /// `MSG_WAITALL`.
    pub waitall: bool,
    /// The room of a `recvmsg`'s control buffer; `None` for `read`, `recv` and `recvfrom`, which have none (and cannot report `MSG_CTRUNC`).
    pub ctl_room: Option<usize>,
}

impl Ask {
    /// Whether the call asks for the handle (the flag RIGHTS): a `recvmsg` always (it must know a record came, to say `MSG_CTRUNC` when it has no room), and a `MSG_WAITALL` call (it
    /// ends at a read that delivered rights); a plain `read` or `recv` does not, and the kernel closes the handle.
    pub fn wants_handle(&self) -> bool {
        self.ctl_room.is_some() || (self.waitall && !self.peek)
    }
}

/// What one receive gives.
#[derive(Debug)]
pub struct Got<H> {
    /// The bytes put in the buffer; 0 is the end of the stream.
    pub n: usize,
    /// The bundle and what the control buffer makes of it: `plan.fit` descriptors are installed and the rest closed (none fit: the whole bundle is closed). A peek's is a duplicate.
    pub rights: Option<(H, ControlPlan)>,
    /// `MSG_CTRUNC`: a descriptor was cut (no room, or a duplicate that could not be made). Only a `recvmsg` has a flag word to carry it.
    pub ctrunc: bool,
    /// The read took a record (not a peek): `MSG_WAITALL` ends here.
    pub delivered: bool,
}

/// One receive, without waiting: one `socket_readv`, and what its answer means for the control buffer.
pub fn recv<W: ReadWire>(w: &mut W, out: &mut W::Out, ask: Ask) -> Result<Got<W::H>, i32> {
    let r = match w.read(out, ask.peek, ask.wants_handle()) {
        Ok(r) => r,
        // The handle table has no room for the handle (QUOTA, nothing taken): as Linux with a full descriptor table, the bytes are returned and the rights are cut. The read is made again
        // without asking, so the kernel closes the record's handle (a peek leaves it), and `MSG_CTRUNC` is set. (The record was in the read's span, or the first call would not have failed.)
        Err(EMFILE) if ask.wants_handle() => {
            let r = w.read(out, ask.peek, false)?;
            return Ok(Got {
                n: r.n,
                rights: None,
                ctrunc: ask.ctl_room.is_some(),
                delivered: !ask.peek,
            });
        }
        Err(e) => return Err(e),
    };
    let (h, cut, delivered) = match r.rights {
        RightsOut::None => (None, false, false),
        RightsOut::Taken(h) => (Some(h), false, true),
        RightsOut::Dup(h, skipped) => (Some(h), skipped, false),
        RightsOut::Cut => (None, true, false),
    };
    let rights = h.map(|h| {
        let plan = plan_control(ask.ctl_room.unwrap_or(0), h.descriptors());
        (h, plan)
    });
    let ctrunc =
        ask.ctl_room.is_some() && (cut || rights.as_ref().is_some_and(|(_, p)| p.truncated));
    Ok(Got {
        n: r.n,
        rights,
        ctrunc,
        delivered,
    })
}

/// Whether a `MSG_WAITALL` receive that has `have` of `want` bytes goes on after `got`: not past a read that delivered rights (Linux's `unix_stream_read_generic` breaks after one),
/// not at the end of the stream, not after a peek, and not once it has all it asked for.
pub fn waitall_continues<H>(have: usize, want: usize, got: &Got<H>, peek: bool) -> bool {
    !peek && got.n > 0 && !got.delivered && have < want
}
