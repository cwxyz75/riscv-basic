//! The AF_UNIX record service (`/svc/unix`, D31, OQ7): the state of a socket description that several processes hold, kept in one place so that a `bind`, `listen`,
//! `connect` or `shutdown` done by one holder is seen by every holder (Linux shares the one description; SKT3 did the same for an IP socket with its stack's record, asked
//! by `Query`). A socket is made with no record, and none is asked for while one process holds it: a description is given a record when it is about to be shared (a `fork`,
//! a started program's bundle, `SCM_RIGHTS`) and could still change.
//!
//! **The record holds no handle, and no body.** The state (a version, a body of bytes and the handles the state made) is **one message in the queue of the record's own channel `R`**,
//! the end every holder holds ([`parked`]: `magic | version | body`, with the handles). `R` is reached only by holders and by bundles in flight, so a description that is sent into a
//! queue only it reaches is held by queue entries alone, and the kernel's collector frees it (INVARIANTS IF1); when `R` closes the server hears `PEER_CLOSED` and drops its slot.
//! The server keeps the version, the claim and the line of waiting claims, and nothing else.
//!
//! **Three kinds of connection.** The *service* connection is what the registry's `Open` of `unix` gives. `Make` on it makes a record: **the maker makes a channel** and sends the server's end after the state's handles, keeping the other
//! end as `R`, the *record* connection (the maker's job pays for both ends and for every message parked, whatever queue capacity a holder sets: a holder that never trims fills the
//! maker's quota and gets `QUOTA`, and no one else's): **every holder holds a handle to that one end** (a `fork` clones the handle, a bundle or a message carries a duplicate), so the kernel
//! counts the holders. `Claim` on `R` carries one end `T` of a channel the caller made: the server serves the other end, and the caller **holds the record's exclusive claim**
//! until it sends `Commit` on `T` (the new state; the claim ends with it) or `Release`, or closes `T` (a caller that dies releases it, nothing changes). A `Claim` that finds the
//! record claimed is answered when the claim ends, not before: the wait is the server's, ended by the claim's end and nothing else.
//!
//! **Who reads and who writes `R`'s queue.** The server holds the *other* end of the channel: it **only writes** (a message it writes is queued at `R`), and it never reads `R`'s
//! queue and cannot. A holder **reads without a claim and without a call**: it walks `R`'s queue with `channel_read` PEEK|DUP|FROM, which copies each message's bytes and
//! duplicates its handles and leaves it queued, and takes the **newest** message (the last): the message holds the version, the body and the handles of one commit, so a reader never
//! pairs one version's body with another's handles. Only the **claim holder takes** messages out (`channel_read` without PEEK), and only the older ones: **at the start of its claim it
//! takes every message whose version is lower than the version the claim was granted at** (the one the server answers `Claim` with), which removes what a commit left behind and what a
//! claimant that died mid-trim left. So a queue holds at most two messages (the one before a commit and the commit's), and the newest is always the last commit the server accepted.
//!
//! **The commit order.** `Commit` is the server's act and one act: it writes the new message to `R` (queued behind the old one), then raises its version, then flips the change
//! bit of `R` ([`CHANGED_A`], [`CHANGED_B`]), then answers and passes the claim on. A holder that dies before the server reads its `Commit` changes nothing (the record stays at the
//! older consistent version); one that dies after it has changed the record and the flip is the server's, so no poller is left asleep on a change that happened. Nothing a holder does
//! after `Commit` is part of it.
//!
//! **Trust.** The maker chooses the server's end of `R` (`Make` refuses one that is not a channel end with READ, WRITE and SIGNAL_PEER, a peer and an empty queue). A maker that kept a duplicate of that end can write into `R`'s queue (forge states, queue a message no walk can pass) and read what holders send the server, **for its own record only**: the holders of one description trust each other as the holders of a Linux open file description do. The queue is charged to the maker's job, which a holder in another job can fill by never taking old states out (the maker's other IPC then answers `QUOTA`). **A wait on the change bit is armed before the state is looked at** (an EDGE binding: every commit after it is kept), never a level taken after the look, which an even number of commits would leave as it was.
//!
//! **A state is an opaque body and up to three handles.** The server reads neither (the library's `unix.rs` makes them and reads them back); it keeps a version, which a
//! `Commit` raises by one.
//!
//! Requests: `txid u32 | op u16 | arg u16 | ...`; replies: `txid u32 | status i32 | ver u64` (the version only for `Claim` and `Commit`; an `Info` reply has its own body, below).
//! Everything is little endian.
use crate::{new_buf, rd_u16, rd_u32, rd_u64, Enc};
use falloc::{FVec, NoMemory};

pub mod op {
    /// On the service connection: make a record from the body and the state's handles (`arg` is their number), **and one more handle after them: the server's end of the channel the maker made**. Answers version 1 (the maker's own end is `R`). The state is parked in `R`'s queue as version 1.
    pub const MAKE: u16 = 1;
    /// (2 was `Get`: a read is a peek of `R`'s queue, no call; the number is not reused.)
    /// On `R`: one handle, the end `T` of a channel of the caller's. Answers the record's version once the claim is the caller's.
    pub const CLAIM: u16 = 3;
    /// On `T`: the new state, with its handles. The server parks it in `R`'s queue, raises the version, flips `R`'s change bit, answers the new version and **ends the claim**.
    pub const COMMIT: u16 = 4;
    /// On any connection: the server's counts, for the tests.
    pub const INFO: u16 = 5;
    /// On `T`: end the claim with no change (a holder that is done with a claim it did not commit; closing `T` does the same, but a `fork` may have cloned `T`, and the
    /// server then never hears the close). Answers `OK`.
    pub const RELEASE: u16 = 6;
}

/// The user bits of `R` that the server flips at each commit (`object_signal_peer` on its end, so every holder's end shows them): **each commit raises one of the two** (A at an odd
/// commit, B at an even one) and lowers the other. A watcher binds **both, together with PEER_CLOSED** (a server that died after it parked a commit and before it flipped says so by
/// PEER_CLOSED alone), edge-triggered and before it looks at the state: every commit after the bind is then a packet, whatever the count, and a bit that is up at the bind is
/// reported once. Nobody binds the one that is down or reads which is up (that was an alternation a waiter did not need), and nobody lowers anything.
pub const CHANGED_A: u32 = 1 << 24;
pub const CHANGED_B: u32 = 1 << 25;

pub mod status {
    pub const OK: i32 = 0;
    pub const BAD_REQUEST: i32 = 1;
    /// A `Commit` on a connection that is not of that kind, or a claim that is not the record's now.
    pub const NOT_YOURS: i32 = 2;
    /// The server's heap could not hold the request (the server keeps running).
    pub const NO_MEMORY: i32 = 3;
    /// The caller's account is at its limit of connections.
    pub const QUOTA: i32 = 4;
    /// The record is gone (its last holder closed it while a claim waited).
    pub const GONE: i32 = 5;
}

/// The most handles a record's state has.
pub const MAX_HANDLES: usize = 3;
/// The longest body (a socket's state is under 300 bytes: the role, its name and its peer's).
pub const MAX_BODY: usize = 1024;
/// The first word of a parked message ("UXR1"): it is not a request's or a reply's `txid`, so that a reader of `R`'s queue that finds a message there knows what it is.
pub const PARKED_MAGIC: u32 = 0x3152_5855;
/// The bytes before the body of a parked message: the magic and the version.
pub const PARKED_HEADER: usize = 12;
/// The longest parked message.
pub const PARKED_MAX: usize = PARKED_HEADER + MAX_BODY;
pub const REQUEST_HEADER: usize = 8;
pub const REPLY_HEADER: usize = 8;

/// What a request asks.
#[derive(Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Make { handles: usize, body: &'a [u8] },
    Claim,
    Commit { body: &'a [u8] },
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
        op::CLAIM if arg == 0 && rest.is_empty() => Request::Claim,
        op::COMMIT if arg == 0 && !rest.is_empty() && rest.len() <= MAX_BODY => {
            Request::Commit { body: rest }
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

pub fn encode_claim(txid: u32) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| header(out, txid, op::CLAIM, 0, 0)?.done())
}

pub fn encode_commit(txid: u32, body: &[u8]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = header(out, txid, op::COMMIT, 0, body.len())?;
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

/// The bytes of [`encode_status`], with no allocation.
pub fn status_bytes(txid: u32, status: i32) -> [u8; REPLY_HEADER] {
    let mut out = [0u8; REPLY_HEADER];
    out[0..4].copy_from_slice(&txid.to_le_bytes());
    out[4..8].copy_from_slice(&status.to_le_bytes());
    out
}

/// A reply that carries no state: `txid | status`.
pub fn encode_status(txid: u32, status: i32) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = Enc::new(out, REPLY_HEADER)?;
        e.u32(txid).i32(status);
        e.done()
    })
}

/// The bytes of [`encode_ver`], with no allocation.
pub fn ver_bytes(txid: u32, ver: u64) -> [u8; REPLY_HEADER + 8] {
    let mut out = [0u8; REPLY_HEADER + 8];
    out[0..REPLY_HEADER].copy_from_slice(&status_bytes(txid, status::OK));
    out[REPLY_HEADER..].copy_from_slice(&ver.to_le_bytes());
    out
}

/// An `OK` reply with the record's version (`Claim`, `Commit`, and `Make`'s version 1).
pub fn encode_ver(txid: u32, ver: u64) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = Enc::new(out, REPLY_HEADER + 8)?;
        e.u32(txid).i32(status::OK).u64(ver);
        e.done()
    })
}

/// `(txid, status, rest)`.
pub fn decode_reply(b: &[u8]) -> Option<(u32, i32, &[u8])> {
    Some((rd_u32(b, 0)?, rd_u32(b, 4)? as i32, b.get(REPLY_HEADER..)?))
}

/// The version of an `OK` reply of `Claim`, `Commit` or `Make`.
pub fn decode_ver(rest: &[u8]) -> Option<u64> {
    rd_u64(rest, 0)
}

/// The parked message of a state: `magic | version | body` (its handles ride with it).
pub fn encode_parked(ver: u64, body: &[u8]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| {
        let mut e = Enc::new(out, PARKED_HEADER + body.len())?;
        e.u32(PARKED_MAGIC).u64(ver).bytes(body);
        e.done()
    })
}

/// The version and body of a parked message; `None` for anything else (a short message, another magic, no body, a body that is too long).
pub fn decode_parked(b: &[u8]) -> Option<(u64, &[u8])> {
    if rd_u32(b, 0)? != PARKED_MAGIC {
        return None;
    }
    let body = b.get(PARKED_HEADER..)?;
    if body.is_empty() || body.len() > MAX_BODY {
        return None;
    }
    Some((rd_u64(b, 4)?, body))
}

/// **The trim rule** (the claim holder's, at the start of its claim): a message at the front of `R`'s queue whose version is below the version the claim was granted at is taken
/// out; the first that is not stops it. Pure, so that the host model and the library apply one rule.
pub const fn trim_takes(front_ver: u64, claim_ver: u64) -> bool {
    front_ver < claim_ver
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
            decode_request(&encode_claim(9).unwrap()),
            Ok((9, Request::Claim))
        );
        assert_eq!(
            decode_request(&encode_commit(1, b"x").unwrap()),
            Ok((1, Request::Commit { body: b"x" }))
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
        let long = std::vec![0u8; MAX_BODY + 1];
        assert_eq!(
            decode_request(&encode_make(3, 1, &long).unwrap()),
            Err(Some(3))
        );
        assert_eq!(
            decode_request(&encode_commit(3, &long).unwrap()),
            Err(Some(3))
        );
        assert_eq!(
            decode_request(&encode_commit(3, b"").unwrap()),
            Err(Some(3))
        );
        let max = std::vec![0u8; MAX_BODY];
        assert!(decode_request(&encode_make(3, 1, &max).unwrap()).is_ok());
        assert!(decode_request(&encode_commit(3, &max).unwrap()).is_ok());
        assert_eq!(decode_request(&[1, 0, 0, 0, 99, 0, 0, 0]), Err(Some(1)));
        // (op 2 was `Get`: retired, a read is a peek of R's queue)
        assert_eq!(decode_request(&[1, 0, 0, 0, 2, 0, 0, 0]), Err(Some(1)));
        // a stray argument on Release, and the retired `keep` bit of Commit
        assert_eq!(decode_request(&[1, 0, 0, 0, 6, 0, 1, 0]), Err(Some(1)));
        let mut c = encode_commit(4, b"x").unwrap().to_vec();
        c[6] = 1;
        assert_eq!(decode_request(&c), Err(Some(4)));
        // a claim carries nothing in its body now
        let mut cl = encode_claim(5).unwrap().to_vec();
        cl.push(0);
        assert_eq!(decode_request(&cl), Err(Some(5)));
        assert_eq!(decode_request(&[1, 0]), Err(None));
        let m = encode_commit(1, b"abc").unwrap();
        // (every prefix of a commit that cuts into its header is refused)
        for n in 0..REQUEST_HEADER {
            assert!(decode_request(&m[..n]).is_err());
        }
    }

    #[test]
    fn replies_round_trip() {
        let r = encode_ver(5, 9).unwrap();
        let (t, s, rest) = decode_reply(&r).unwrap();
        assert_eq!((t, s), (5, status::OK));
        assert_eq!(decode_ver(rest), Some(9));
        assert_eq!(decode_ver(&rest[..7]), None);
        let i = Info {
            records: 3,
            claims: 1,
            waiting: 2,
        };
        let ir = encode_info_reply(6, &i).unwrap();
        assert_eq!(decode_info(decode_reply(&ir).unwrap().2), Some(i));
        assert_eq!(decode_reply(&[1, 2, 3]), None);
    }

    /// OD467 (a): the message parked in `R`'s queue holds the version and the body together (the handles ride with it), so one read is a whole, consistent state.
    #[test]
    fn a_parked_message_holds_the_version_and_the_body_together() {
        let m = encode_parked(7, b"state").unwrap();
        assert_eq!(m.len(), PARKED_HEADER + 5);
        assert_eq!(decode_parked(&m), Some((7, &b"state"[..])));
        // the layout is part of the wire: magic, version, body
        assert_eq!(&m[..4], b"UXR1");
        assert_eq!(&m[4..12], &7u64.to_le_bytes());
        // the longest state fits PARKED_MAX
        let max = std::vec![9u8; MAX_BODY];
        let m = encode_parked(u64::MAX, &max).unwrap();
        assert_eq!(m.len(), PARKED_MAX);
        assert_eq!(decode_parked(&m), Some((u64::MAX, &max[..])));
        // what is not a parked message: a short one, another first word (a reply's txid), no body, a body that is too long
        assert_eq!(decode_parked(&m[..PARKED_HEADER - 1]), None);
        assert_eq!(decode_parked(&m[..PARKED_HEADER]), None);
        let mut bad = m.to_vec();
        bad[0] ^= 1;
        assert_eq!(decode_parked(&bad), None);
        let reply = encode_ver(1, 2).unwrap();
        assert_eq!(decode_parked(&reply), None);
        let long = std::vec![0u8; MAX_BODY + 1];
        assert_eq!(decode_parked(&encode_parked(1, &long).unwrap()), None);
    }

    #[test]
    fn the_trim_rule_takes_only_what_the_claim_has_passed() {
        assert!(trim_takes(1, 2));
        assert!(!trim_takes(2, 2));
        assert!(!trim_takes(3, 2));
    }

    #[test]
    fn the_change_bits_are_two_user_bits_of_an_end() {
        assert_eq!(CHANGED_A & CHANGED_B, 0);
        assert_eq!((CHANGED_A | CHANGED_B) & !0xff00_0000, 0);
    }
}
