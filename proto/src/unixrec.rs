//! The AF_UNIX record service (`/svc/unix`, D31): the state of a socket description that several processes hold, kept in one place so that a `bind`, `listen`,
//! `connect` or `shutdown` done by one holder is seen by every holder (Linux shares the one description; SKT3 did the same for an IP socket with its stack's record, asked
//! by `Query`). A socket is made with no record, and none is asked for while one process holds it: a description is given a record when it is about to be shared (a `fork`,
//! a started program's bundle, `SCM_RIGHTS`) and could still change.
//!
//! **Three kinds of connection.** The *service* connection is what the registry's `Open` of `unix` gives. `Make` on it makes a record and answers one end of a new channel,
//! the *record* connection `R`: **every holder holds a handle to that one end** (a `fork` clones the handle, a bundle or a message carries a duplicate), so the kernel
//! counts the holders and the server hears `PEER_CLOSED` when the last one lets go, which frees the record and the handles it keeps. `Get` on `R` answers the record's state
//! (its version, its bytes and duplicates of its handles). `Claim` on `R` carries one end `T` of a channel the caller made: the server serves the other end, and the caller
//! **holds the record's exclusive claim** until it sends `Commit` on `T` (the new state) or closes `T` (a caller that dies releases it, nothing changes). A `Claim` that
//! finds the record claimed is answered when the claim ends, not before: the wait is the server's, ended by the claim's end and nothing else.
//!
//! **A state is an opaque body and up to three handles.** The server reads neither (the library's `unix.rs` makes them and reads them back); it keeps a version, which a
//! `Commit` raises by one, so that a holder that has the state at version `v` is answered "unchanged" (no body, no handles) when it asks again with `since = v`.
//!
//! Requests: `txid u32 | op u16 | arg u16 | ...`; replies: `txid u32 | status i32 | ver u64 | body` (the last two only for `OK`; a reply to `Commit` or `Info` has its
//! own body, below). Everything is little endian.
use crate::{new_buf, rd_u16, rd_u32, rd_u64, Enc};
use falloc::{FVec, NoMemory};

pub mod op {
    /// On the service connection: make a record from the body and the handles (`arg` is their number); answers `R` as the one handle.
    pub const MAKE: u16 = 1;
    /// On `R`: `since u64`. Answers the state, or `OK` with the version alone when it is `since`.
    pub const GET: u16 = 2;
    /// On `R`: `since u64`, and one handle, the end `T` of a channel of the caller's. Answers as `GET` (the version alone when it is `since`) once the claim is the caller's.
    pub const CLAIM: u16 = 3;
    /// On `T`: the new state (`arg` bit 0 [`KEEP`]: the handles stay as they are, none are sent). Ends the claim; answers the new version.
    pub const COMMIT: u16 = 4;
    /// On any connection: the server's counts, for the tests.
    pub const INFO: u16 = 5;
    /// On `T`: end the claim with no change (a holder that is done with a claim it did not commit; closing `T` does the same, but a `fork` may have cloned `T`, and the
    /// server then never hears the close). Answers `OK`.
    pub const RELEASE: u16 = 6;
}

/// `Commit`'s `arg` bit 0: keep the record's handles (the request carries none).
pub const KEEP: u16 = 1;

pub mod status {
    pub const OK: i32 = 0;
    pub const BAD_REQUEST: i32 = 1;
    /// A `Commit` or a `Get` on a connection that is not of that kind, or a claim that is not the record's now.
    pub const NOT_YOURS: i32 = 2;
    /// The server's heap could not hold the request (the server keeps running).
    pub const NO_MEMORY: i32 = 3;
    /// The caller's account is at its limit of connections.
    pub const QUOTA: i32 = 4;
    /// The record is gone (its last holder closed it while a claim waited).
    pub const GONE: i32 = 5;
}

/// The most handles a record keeps.
pub const MAX_HANDLES: usize = 3;
/// The longest body (a socket's state is under 300 bytes; a stream's remnant of a side message is up to 32 KiB, D33).
pub const MAX_BODY: usize = 40 * 1024;
pub const REQUEST_HEADER: usize = 8;
pub const REPLY_HEADER: usize = 8;

/// What a request asks.
#[derive(Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Make { handles: usize, body: &'a [u8] },
    Get { since: u64 },
    Claim { since: u64 },
    Commit { keep: bool, body: &'a [u8] },
    Info,
    Release,
}

/// `txid` and the request of `b`; `Err(Some(txid))` for a malformed one that had a `txid`.
pub fn decode_request(b: &[u8]) -> Result<(u32, Request<'_>), Option<u32>> {
    let txid = rd_u32(b, 0);
    let (Some(t), Some(op), Some(arg)) = (txid, rd_u16(b, 4), rd_u16(b, 6)) else {
        return Err(txid);
    };
    let rest = &b[REQUEST_HEADER..];
    let r = match op {
        op::MAKE
            if usize::from(arg) <= MAX_HANDLES && !rest.is_empty() && rest.len() <= MAX_BODY =>
        {
            Request::Make {
                handles: usize::from(arg),
                body: rest,
            }
        }
        op::GET if arg == 0 && rest.len() == 8 => Request::Get {
            since: rd_u64(rest, 0).ok_or(txid)?,
        },
        op::CLAIM if arg == 0 && rest.len() == 8 => Request::Claim {
            since: rd_u64(rest, 0).ok_or(txid)?,
        },
        op::COMMIT if arg & !KEEP == 0 && !rest.is_empty() && rest.len() <= MAX_BODY => {
            Request::Commit {
                keep: arg & KEEP != 0,
                body: rest,
            }
        }
        op::INFO if arg == 0 && rest.is_empty() => Request::Info,
        op::RELEASE if arg == 0 && rest.is_empty() => Request::Release,
        _ => return Err(txid),
    };
    Ok((t, r))
}

fn header(
    out: &mut FVec<u8>,
    txid: u32,
    op: u16,
    arg: u16,
    tail: usize,
) -> Result<Enc<'_>, NoMemory> {
    let mut e = Enc::new(out, REQUEST_HEADER + tail)?;
    e.u32(txid).u16(op).u16(arg);
    Ok(e)
}

/// `Make`: the body of the record and the number of handles that go with the request.
pub fn encode_make(txid: u32, handles: usize, body: &[u8]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = header(out, txid, op::MAKE, handles as u16, body.len())?;
        e.bytes(body);
        e.done()
    })
}

pub fn encode_get(txid: u32, since: u64) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = header(out, txid, op::GET, 0, 8)?;
        e.u64(since);
        e.done()
    })
}

pub fn encode_claim(txid: u32, since: u64) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = header(out, txid, op::CLAIM, 0, 8)?;
        e.u64(since);
        e.done()
    })
}

pub fn encode_commit(txid: u32, keep: bool, body: &[u8]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = header(
            out,
            txid,
            op::COMMIT,
            if keep { KEEP } else { 0 },
            body.len(),
        )?;
        e.bytes(body);
        e.done()
    })
}

pub fn encode_release(txid: u32) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| header(out, txid, op::RELEASE, 0, 0)?.done())
}

pub fn encode_info(txid: u32) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| header(out, txid, op::INFO, 0, 0)?.done())
}

/// A reply that carries no state: `txid | status`.
pub fn encode_status(txid: u32, status: i32) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = Enc::new(out, REPLY_HEADER)?;
        e.u32(txid).i32(status);
        e.done()
    })
}

/// An `OK` reply with the version and a body (empty: nothing changed, or the reply of a `Commit`).
pub fn encode_state(txid: u32, ver: u64, body: &[u8]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = Enc::new(out, REPLY_HEADER + 8 + body.len())?;
        e.u32(txid).i32(status::OK).u64(ver).bytes(body);
        e.done()
    })
}

/// `(txid, status, rest)`.
pub fn decode_reply(b: &[u8]) -> Option<(u32, i32, &[u8])> {
    Some((rd_u32(b, 0)?, rd_u32(b, 4)? as i32, b.get(REPLY_HEADER..)?))
}

/// The body of an `OK` state reply: `(version, body)`.
pub fn decode_state(rest: &[u8]) -> Option<(u64, &[u8])> {
    Some((rd_u64(rest, 0)?, rest.get(8..)?))
}

/// What `Info` answers: the records, the claims held and the claims waiting.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Info {
    pub records: u32,
    pub claims: u32,
    pub waiting: u32,
}

pub fn encode_info_reply(txid: u32, i: &Info) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = Enc::new(out, REPLY_HEADER + 12)?;
        e.u32(txid)
            .i32(status::OK)
            .u32(i.records)
            .u32(i.claims)
            .u32(i.waiting);
        e.done()
    })
}

pub fn decode_info(rest: &[u8]) -> Option<Info> {
    Some(Info {
        records: rd_u32(rest, 0)?,
        claims: rd_u32(rest, 4)?,
        waiting: rd_u32(rest, 8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip() {
        let m = encode_make(7, 2, b"abc").unwrap();
        assert_eq!(
            decode_request(&m),
            Ok((
                7,
                Request::Make {
                    handles: 2,
                    body: b"abc"
                }
            ))
        );
        assert_eq!(
            decode_request(&encode_get(8, 5).unwrap()),
            Ok((8, Request::Get { since: 5 }))
        );
        assert_eq!(
            decode_request(&encode_claim(9, 0).unwrap()),
            Ok((9, Request::Claim { since: 0 }))
        );
        assert_eq!(
            decode_request(&encode_commit(1, true, b"x").unwrap()),
            Ok((
                1,
                Request::Commit {
                    keep: true,
                    body: b"x"
                }
            ))
        );
        assert_eq!(
            decode_request(&encode_info(2).unwrap()),
            Ok((2, Request::Info))
        );
        assert_eq!(
            decode_request(&encode_release(3).unwrap()),
            Ok((3, Request::Release))
        );
    }

    #[test]
    fn what_is_not_a_request_is_refused() {
        // too many handles, no body, a body that is too long, an unknown op, a stray argument, a short message
        assert_eq!(
            decode_request(&encode_make(3, 4, b"a").unwrap()),
            Err(Some(3))
        );
        assert_eq!(
            decode_request(&encode_make(3, 1, b"").unwrap()),
            Err(Some(3))
        );
        let long = alloc::vec![0u8; MAX_BODY + 1];
        assert_eq!(
            decode_request(&encode_make(3, 1, &long).unwrap()),
            Err(Some(3))
        );
        let max = alloc::vec![0u8; MAX_BODY];
        assert!(decode_request(&encode_make(3, 1, &max).unwrap()).is_ok());
        assert_eq!(decode_request(&[1, 0, 0, 0, 99, 0, 0, 0]), Err(Some(1)));
        assert_eq!(decode_request(&[1, 0, 0, 0, 5, 0, 1, 0]), Err(Some(1)));
        assert_eq!(decode_request(&[1, 0]), Err(None));
        let mut c = encode_commit(4, false, b"x").unwrap().to_vec();
        c[6] = 2;
        assert_eq!(decode_request(&c), Err(Some(4)));
        for n in 0..m_len() {
            assert!(decode_request(&encode_get(1, 1).unwrap()[..n]).is_err());
        }
    }

    fn m_len() -> usize {
        encode_get(1, 1).unwrap().len()
    }

    #[test]
    fn replies_round_trip() {
        let r = encode_state(5, 9, b"state").unwrap();
        let (t, s, rest) = decode_reply(&r).unwrap();
        assert_eq!((t, s), (5, status::OK));
        assert_eq!(decode_state(rest), Some((9, &b"state"[..])));
        let u = encode_state(5, 9, b"").unwrap();
        assert_eq!(
            decode_state(decode_reply(&u).unwrap().2),
            Some((9, &b""[..]))
        );
        let i = Info {
            records: 3,
            claims: 1,
            waiting: 2,
        };
        let ir = encode_info_reply(6, &i).unwrap();
        assert_eq!(decode_info(decode_reply(&ir).unwrap().2), Some(i));
        assert_eq!(decode_reply(&[1, 2, 3]), None);
    }
}
