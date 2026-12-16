//! The block protocol (S6-SPEC section 5): request/response over a channel, one transaction id per
//! call. All integers are little-endian.
//!
//! Request: `txid u32 | op u16 | flags u16 (0) | sector u64 | count u32 | data`.
//!
//! **Two transports** (OD278 D4, SIO3). The channel carries control (`Info`, `Attach`) and, for a client that wants no shared memory, `Read`,
//! `Write` and `Flush` of at most [`CHANNEL_IO_SECTORS`]. After [`Op::Attach`] the same requests go through [`ring`]: fixed records in two
//! rings of a VMO the client owns, data in the rest of it, up to [`MAX_IO_SECTORS`] a request.
//! Reply:   `txid u32 | status i32 | body`.
//! `Info` has no data and its reply body is `sectors u64 | sector_size u32 | flags u32 | max_io u32`
//! (flags bit 0: read only). `Read`'s reply body is `count * 512` bytes. `Write` carries
//! `count * 512` bytes of data. `Flush` has neither.

use crate::retry::Retry;
use crate::{rd_u16, rd_u32, rd_u64};
use alloc::vec::Vec;

pub const SECTOR: usize = 512;
/// Most sectors one request moves, through the ring (128 KiB, OD382).
pub const MAX_IO_SECTORS: u32 = 256;
/// Most sectors one `Read` or `Write` message on the channel moves (8 KiB, S6-SPEC section 5): what `Info` reports.
pub const CHANNEL_IO_SECTORS: u32 = 16;
pub const REQ_HEADER: usize = 20;
pub const REPLY_HEADER: usize = 8;
pub const INFO_BODY: usize = 20;

pub const OP_INFO: u16 = 1;
pub const OP_READ: u16 = 2;
pub const OP_WRITE: u16 = 3;
pub const OP_FLUSH: u16 = 4;
/// Set up the ring transport on this channel (it replaces an earlier one): data `data_bytes u32`; handles, in order, the event the client signals
/// for submissions and the event the server signals for completions (both WAIT and SIGNAL). Reply body: `max_io_sectors u32`; reply handle: the
/// ring's VMO, which the **server** makes, both rings' headers written and every page committed, with READ, WRITE, MAP and TRANSFER alone (no
/// RESIZE: the holder cannot take a page from under the server; OD383). The server refuses a client after [`MAX_ATTACHES`] of them.
pub const OP_ATTACH: u16 = 5;
/// The handles of an `Attach` request (the reply carries one, the VMO).
pub const ATTACH_HANDLES: usize = 2;
/// The `Attach`es one connection may make. A client that keeps the VMOs of earlier ones keeps their pages charged to the server.
pub const MAX_ATTACHES: u32 = 32;

/// Every request of the block protocol and how it is made safe to repeat after a timeout (OD189, OD193). A write names its sectors
/// and the block channel has one client, so it is idempotent.
pub const REQUESTS: &[(&str, u16, Retry)] = &[
    ("blk::OP_INFO", OP_INFO, Retry::ReadOnly),
    ("blk::OP_READ", OP_READ, Retry::ReadOnly),
    ("blk::OP_WRITE", OP_WRITE, Retry::Idempotent),
    ("blk::OP_FLUSH", OP_FLUSH, Retry::Idempotent),
    ("blk::OP_ATTACH", OP_ATTACH, Retry::Idempotent),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum Status {
    Ok = 0,
    BadRange = 1,
    TooBig = 2,
    ReadOnly = 3,
    IoError = 4,
    Timeout = 5,
    BadRequest = 6,
    /// The server's heap could not hold the reply (QDEF0): nothing was done that a retry would repeat wrongly, and the server keeps running.
    NoMemory = 7,
}

impl Status {
    pub fn from_i32(v: i32) -> Option<Status> {
        Some(match v {
            0 => Status::Ok,
            1 => Status::BadRange,
            2 => Status::TooBig,
            3 => Status::ReadOnly,
            4 => Status::IoError,
            5 => Status::Timeout,
            6 => Status::BadRequest,
            7 => Status::NoMemory,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op<'a> {
    Info,
    Read {
        sector: u64,
        count: u32,
    },
    Write {
        sector: u64,
        count: u32,
        data: &'a [u8],
    },
    Flush,
    Attach {
        data_bytes: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request<'a> {
    pub txid: u32,
    pub op: Op<'a>,
}

/// What `Info` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Info {
    pub sectors: u64,
    pub sector_size: u32,
    pub read_only: bool,
    pub max_io: u32,
}

/// A malformed request: the transaction id (when the header was long enough to carry one) so the
/// server can still answer BAD_REQUEST.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Malformed {
    pub txid: Option<u32>,
}

impl Request<'_> {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }

    /// [`Self::encode`] into a buffer the caller keeps (emptied first).
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        let attach;
        let (code, sector, count, data): (u16, u64, u32, &[u8]) = match &self.op {
            Op::Info => (OP_INFO, 0, 0, &[]),
            Op::Read { sector, count } => (OP_READ, *sector, *count, &[]),
            Op::Write {
                sector,
                count,
                data,
            } => (OP_WRITE, *sector, *count, data),
            Op::Flush => (OP_FLUSH, 0, 0, &[]),
            Op::Attach { data_bytes } => {
                attach = data_bytes.to_le_bytes();
                (OP_ATTACH, 0, 0, &attach)
            }
        };
        out.clear();
        out.reserve(REQ_HEADER + data.len());
        out.extend_from_slice(&self.txid.to_le_bytes());
        out.extend_from_slice(&code.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&sector.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(data);
    }
}

/// Decode a request. Structure only: a count of zero or past `MAX_IO_SECTORS`, or a range past
/// the end of the disk, is for [`check`] to judge with a proper status.
pub fn decode_request(b: &[u8]) -> Result<Request<'_>, Malformed> {
    let txid = rd_u32(b, 0);
    let bad = Malformed { txid };
    if b.len() < REQ_HEADER {
        return Err(bad);
    }
    let (Some(txid), Some(op), Some(flags), Some(sector), Some(count)) = (
        rd_u32(b, 0),
        rd_u16(b, 4),
        rd_u16(b, 6),
        rd_u64(b, 8),
        rd_u32(b, 16),
    ) else {
        return Err(bad);
    };
    if flags != 0 {
        return Err(bad);
    }
    let data = &b[REQ_HEADER..];
    let op = match op {
        OP_INFO if data.is_empty() && sector == 0 && count == 0 => Op::Info,
        OP_FLUSH if data.is_empty() && sector == 0 && count == 0 => Op::Flush,
        OP_READ if data.is_empty() => Op::Read { sector, count },
        OP_ATTACH if data.len() == 4 && sector == 0 && count == 0 => Op::Attach {
            data_bytes: rd_u32(data, 0).ok_or(bad)?,
        },
        OP_WRITE if data.len() as u64 == u64::from(count) * SECTOR as u64 => Op::Write {
            sector,
            count,
            data,
        },
        _ => return Err(bad),
    };
    Ok(Request { txid, op })
}

/// The status an I/O of `count` sectors at `sector` gets on a disk of `sectors` sectors, over a transport whose requests move at most
/// `limit` sectors.
pub fn check(
    sectors: u64,
    read_only: bool,
    writing: bool,
    sector: u64,
    count: u32,
    limit: u32,
) -> Status {
    if count == 0 {
        return Status::BadRequest;
    }
    if count > limit {
        return Status::TooBig;
    }
    if writing && read_only {
        return Status::ReadOnly;
    }
    match sector.checked_add(u64::from(count)) {
        Some(end) if end <= sectors => Status::Ok,
        _ => Status::BadRange,
    }
}

pub fn encode_reply(txid: u32, status: Status, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(REPLY_HEADER + body.len());
    out.extend_from_slice(&txid.to_le_bytes());
    out.extend_from_slice(&(status as i32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// [`encode_reply`] without an abort: the reply, else the header alone with `NO_MEMORY` (a reply that cannot be built is refused, and the
/// connection lives), else `None` (not even the header fits: the caller ends the connection).
pub fn try_encode_reply(
    txid: u32,
    status: Status,
    body: &[u8],
    reserve: crate::Reserve<'_>,
) -> Option<Vec<u8>> {
    let t = txid.to_le_bytes();
    crate::build(&[&t, &(status as i32).to_le_bytes(), body], reserve)
        .or_else(|| crate::build(&[&t, &(Status::NoMemory as i32).to_le_bytes()], reserve))
}

pub fn encode_info(i: &Info) -> Vec<u8> {
    info_bytes(i).to_vec()
}

/// The bytes of [`encode_info`], with no allocation.
pub fn info_bytes(i: &Info) -> [u8; INFO_BODY] {
    let mut b = [0u8; INFO_BODY];
    b[0..8].copy_from_slice(&i.sectors.to_le_bytes());
    b[8..12].copy_from_slice(&i.sector_size.to_le_bytes());
    b[12..16].copy_from_slice(&u32::from(i.read_only).to_le_bytes());
    b[16..20].copy_from_slice(&i.max_io.to_le_bytes());
    b
}

/// Split a reply into `(txid, status, body)`.
pub fn decode_reply(b: &[u8]) -> Option<(u32, Status, &[u8])> {
    let status = Status::from_i32(rd_u32(b, 4)? as i32)?;
    Some((rd_u32(b, 0)?, status, &b[REPLY_HEADER..]))
}

pub fn decode_info(body: &[u8]) -> Option<Info> {
    if body.len() != INFO_BODY {
        return None;
    }
    Some(Info {
        sectors: rd_u64(body, 0)?,
        sector_size: rd_u32(body, 8)?,
        read_only: rd_u32(body, 12)? & 1 != 0,
        max_io: rd_u32(body, 16)?,
    })
}

/// The ring transport (SIO3): what both sides agree on. The VMO holds the submission ring at byte 0, the completion ring at
/// [`ring::CQ_OFFSET`] (both `kcore::ring` single-producer shapes of [`ring::ENTRIES`] records) and the data at [`ring::DATA_OFFSET`].
/// The client has at most [`ring::ENTRIES`] requests outstanding, so the completion ring of an honest client never fills. Completions
/// may come in any order; the `id` says which request.
pub mod ring {
    use super::{check, Status, MAX_IO_SECTORS, OP_FLUSH, OP_READ, OP_WRITE, SECTOR};

    pub const ENTRIES: u32 = 32;
    pub const REQ_WORDS: usize = 8;
    pub const CPL_WORDS: usize = 4;
    pub const CQ_OFFSET: usize = 4096;
    pub const DATA_OFFSET: usize = 8192;
    /// The most data bytes a ring may have.
    pub const MAX_DATA: u32 = 1 << 20;

    /// A submission.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Entry {
        pub id: u32,
        pub op: u16,
        pub sector: u64,
        pub count: u32,
        /// Where in the data area the request's `count * 512` bytes are (a multiple of 512); 0 for a flush.
        pub data_off: u32,
    }

    impl Entry {
        pub fn words(&self) -> [u32; REQ_WORDS] {
            [
                self.id,
                u32::from(self.op),
                self.sector as u32,
                (self.sector >> 32) as u32,
                self.count,
                self.data_off,
                0,
                0,
            ]
        }

        pub fn from_words(w: &[u32; REQ_WORDS]) -> Entry {
            Entry {
                id: w[0],
                op: w[1] as u16,
                sector: u64::from(w[2]) | u64::from(w[3]) << 32,
                count: w[4],
                data_off: w[5],
            }
        }

        /// The status the server gives this submission before it touches the device (`Ok`: go on). Nothing in it is trusted.
        pub fn judge(&self, sectors: u64, read_only: bool, data_bytes: u32) -> Status {
            let writing = match self.op {
                OP_FLUSH if self.count == 0 && self.sector == 0 && self.data_off == 0 => {
                    return if read_only {
                        Status::ReadOnly
                    } else {
                        Status::Ok
                    };
                }
                OP_READ => false,
                OP_WRITE => true,
                _ => return Status::BadRequest,
            };
            let st = check(
                sectors,
                read_only,
                writing,
                self.sector,
                self.count,
                MAX_IO_SECTORS,
            );
            if st != Status::Ok {
                return st;
            }
            let end = u64::from(self.data_off) + u64::from(self.count) * SECTOR as u64;
            if !(self.data_off as usize).is_multiple_of(SECTOR) || end > u64::from(data_bytes) {
                return Status::BadRequest;
            }
            Status::Ok
        }
    }

    /// A completion: the request's id and its status.
    pub fn completion(id: u32, status: Status) -> [u32; CPL_WORDS] {
        [id, status as i32 as u32, 0, 0]
    }

    pub fn decode_completion(w: &[u32; CPL_WORDS]) -> Option<(u32, Status)> {
        Some((w[0], Status::from_i32(w[1] as i32)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn golden_encodings() {
        let r = Request {
            txid: 7,
            op: Op::Read {
                sector: 0x0102,
                count: 3,
            },
        };
        assert_eq!(
            r.encode(),
            [7, 0, 0, 0, 2, 0, 0, 0, 2, 1, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0]
        );
        let data = vec![0xabu8; 1024];
        let w = Request {
            txid: 9,
            op: Op::Write {
                sector: 5,
                count: 2,
                data: &data,
            },
        };
        let e = w.encode();
        assert_eq!(
            &e[..20],
            &[9, 0, 0, 0, 3, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0]
        );
        assert_eq!(e.len(), 20 + 1024);
        assert_eq!(decode_request(&e), Ok(w));
        assert_eq!(
            encode_reply(7, Status::BadRange, &[]),
            [7, 0, 0, 0, 1, 0, 0, 0]
        );
        let info = Info {
            sectors: 32768,
            sector_size: 512,
            read_only: false,
            max_io: 16,
        };
        assert_eq!(
            encode_info(&info),
            [0, 0x80, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0]
        );
        assert_eq!(decode_info(&encode_info(&info)), Some(info));
    }

    #[test]
    fn round_trips() {
        for op in [
            Op::Info,
            Op::Flush,
            Op::Read {
                sector: u64::MAX,
                count: u32::MAX,
            },
        ] {
            let r = Request { txid: 1, op };
            // Info and Flush must have zero sector and count; the others anything
            assert_eq!(decode_request(&r.encode()), Ok(r));
        }
    }

    #[test]
    fn malformed_requests_are_refused_with_the_txid_when_there_is_one() {
        assert_eq!(decode_request(&[]), Err(Malformed { txid: None }));
        assert_eq!(decode_request(&[1, 2, 3]), Err(Malformed { txid: None }));
        assert_eq!(
            decode_request(&[5, 0, 0, 0, 9]),
            Err(Malformed { txid: Some(5) })
        );
        let mut ok = Request {
            txid: 4,
            op: Op::Info,
        }
        .encode();
        ok[6] = 1; // flags
        assert_eq!(decode_request(&ok), Err(Malformed { txid: Some(4) }));
        let mut unknown = Request {
            txid: 4,
            op: Op::Info,
        }
        .encode();
        unknown[4] = 99;
        assert_eq!(decode_request(&unknown), Err(Malformed { txid: Some(4) }));
        // Info with a nonzero sector, or trailing data, is not Info
        let mut info = Request {
            txid: 4,
            op: Op::Info,
        }
        .encode();
        info[8] = 1;
        assert!(decode_request(&info).is_err());
        let mut read = Request {
            txid: 4,
            op: Op::Read {
                sector: 0,
                count: 1,
            },
        }
        .encode();
        read.push(0);
        assert!(decode_request(&read).is_err(), "a read carries no data");
        // a write whose data length is not count * 512
        let mut w = Request {
            txid: 4,
            op: Op::Write {
                sector: 0,
                count: 1,
                data: &[0; 512],
            },
        }
        .encode();
        w.pop();
        assert!(decode_request(&w).is_err());
    }

    #[test]
    fn check_judges_ranges_and_sizes() {
        assert_eq!(
            check(100, false, false, 0, 0, CHANNEL_IO_SECTORS),
            Status::BadRequest
        );
        assert_eq!(
            check(100, false, false, 0, 17, CHANNEL_IO_SECTORS),
            Status::TooBig
        );
        assert_eq!(
            check(100, false, false, 0, 16, CHANNEL_IO_SECTORS),
            Status::Ok
        );
        assert_eq!(
            check(100, false, false, 84, 16, CHANNEL_IO_SECTORS),
            Status::Ok
        );
        assert_eq!(
            check(100, false, false, 85, 16, CHANNEL_IO_SECTORS),
            Status::BadRange
        );
        assert_eq!(
            check(100, false, false, 100, 1, CHANNEL_IO_SECTORS),
            Status::BadRange
        );
        assert_eq!(
            check(100, false, false, u64::MAX, 2, CHANNEL_IO_SECTORS),
            Status::BadRange,
            "no wraparound"
        );
        assert_eq!(
            check(100, true, true, 0, 1, CHANNEL_IO_SECTORS),
            Status::ReadOnly
        );
        assert_eq!(
            check(100, true, false, 0, 1, CHANNEL_IO_SECTORS),
            Status::Ok
        );
        // too big is reported before read-only and range, count 0 before everything
        assert_eq!(
            check(100, true, true, 1000, 99, CHANNEL_IO_SECTORS),
            Status::TooBig
        );
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        let mut x = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..20000 {
            let len = (next() % 64) as usize;
            let b: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            let _ = decode_request(&b);
            let _ = decode_reply(&b);
            let _ = decode_info(&b);
        }
    }

    #[test]
    fn attach_round_trips_and_is_strict() {
        let r = Request {
            txid: 3,
            op: Op::Attach {
                data_bytes: 0x4_0000,
            },
        };
        assert_eq!(decode_request(&r.encode()), Ok(r.clone()));
        let mut long = r.encode();
        long.push(0);
        assert!(decode_request(&long).is_err());
    }

    #[test]
    fn a_ring_entry_round_trips_and_is_judged_like_a_channel_request() {
        use ring::Entry;
        let data = 64 * 4096;
        let e = Entry {
            id: 7,
            op: OP_READ,
            sector: 0x1_0000_0002,
            count: 256,
            data_off: 4096,
        };
        assert_eq!(Entry::from_words(&e.words()), e);
        let j = |e: Entry| e.judge(u64::MAX, false, data);
        assert_eq!(j(e), Status::Ok, "128 KiB in one request");
        assert_eq!(j(Entry { count: 257, ..e }), Status::TooBig);
        assert_eq!(j(Entry { count: 0, ..e }), Status::BadRequest);
        assert_eq!(j(Entry { op: OP_INFO, ..e }), Status::BadRequest);
        assert_eq!(
            j(Entry {
                data_off: 4097,
                ..e
            }),
            Status::BadRequest
        );
        assert_eq!(
            j(Entry {
                data_off: data - 512 * 255,
                ..e
            }),
            Status::BadRequest,
            "past the data area"
        );
        assert_eq!(
            j(Entry {
                data_off: u32::MAX - 511,
                ..e
            }),
            Status::BadRequest
        );
        let w = Entry { op: OP_WRITE, ..e };
        assert_eq!(w.judge(u64::MAX, true, data), Status::ReadOnly);
        assert_eq!(e.judge(100, false, data), Status::BadRange);
        let f = Entry {
            id: 1,
            op: OP_FLUSH,
            sector: 0,
            count: 0,
            data_off: 0,
        };
        assert_eq!(j(f), Status::Ok);
        assert_eq!(f.judge(10, true, data), Status::ReadOnly);
        assert_eq!(j(Entry { count: 1, ..f }), Status::BadRequest);
        for st in [Status::Ok, Status::IoError, Status::Timeout] {
            assert_eq!(
                ring::decode_completion(&ring::completion(9, st)),
                Some((9, st))
            );
        }
        assert_eq!(ring::decode_completion(&[1, 99, 0, 0]), None);
    }
}
