//! Request ids and retries (OD189, OD193; `docs/reference/REQUEST-IDS.md`).
//!
//! A client that stops waiting for a reply does not know whether the server acted. Every request that changes state is either
//! idempotent or carries a request id the server remembers. In every protocol that has replies the request id **is the request's
//! transaction id** (`txid`, the first four bytes: chosen by the client, unique among the requests it has outstanding on a
//! connection), and a **retry** is the same request sent again byte for byte with the one difference that bit 15 of its operation
//! field (bytes 4 and 5) is set ([`RETRY`]). The server's table of recent outcomes (`svc::IdTable`) answers a retry whose id it
//! remembers with the first reply, without acting again; a retry it does not remember (it was forgotten, or never arrived) is acted
//! on as a new request, with the bit cleared before the protocol's decoder sees it.
//!
//! Each protocol module lists its requests in a `REQUESTS` table with the [`Retry`] of each, and `request_key` gives the server the
//! key to look a request up by.

use crate::{rd_u16, rd_u32};

/// Bit 15 of the operation field: this message repeats a request sent before.
pub const RETRY: u16 = 0x8000;

/// How a request is made safe to repeat after a timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retry {
    /// Changes nothing: always safe to repeat.
    ReadOnly,
    /// Changes state, and doing it again later leaves the same state (the inventory says why).
    Idempotent,
    /// Needs a request id: the server remembers its outcome (the connection's recent ones) and a retry gets the first outcome.
    Id,
    /// The message has no reply (a datagram on an endpoint channel): nothing waits, so nothing times out.
    NoReply,
}

/// What a server needs to look a request up in its table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    /// The request id: the transaction id.
    pub id: u32,
    /// The message is marked as a retry.
    pub retry: bool,
    /// The operation needs an id ([`Retry::Id`]): the server keeps its outcome. A key with this false only says that the retry mark
    /// is to be cleared before the decoder sees the message (a read-only or idempotent request is simply done again).
    pub track: bool,
    /// A hash of the request as the client first sent it (the retry bit cleared). A retry whose hash differs from the remembered
    /// request's is a different request that reuses an id, and is acted on.
    pub fp: u64,
}

/// The operation field of a request, without the retry bit.
pub fn op_of(msg: &[u8]) -> Option<u16> {
    Some(rd_u16(msg, 4)? & !RETRY)
}

pub fn is_retry(msg: &[u8]) -> bool {
    rd_u16(msg, 4).is_some_and(|o| o & RETRY != 0)
}

/// Mark a request as a retry of the one sent before (the client's side). A message too short to have an operation is left alone.
pub fn mark(msg: &mut [u8]) {
    if msg.len() >= 6 {
        msg[5] |= 0x80;
    }
}

/// A copy of `msg` marked as a retry.
pub fn marked(msg: &[u8]) -> alloc::vec::Vec<u8> {
    let mut v = msg.to_vec();
    mark(&mut v);
    v
}

/// Clear the retry bit (the server's side, before the protocol's decoder sees the message).
pub fn clear(msg: &mut [u8]) {
    if msg.len() >= 6 {
        msg[5] &= 0x7f;
    }
}

/// How many bytes of a request the hash covers: the header and the start of the data, and the whole length. A request is told
/// from another that reuses its id by its operation, arguments and length; the data of a large write is not hashed.
const FP_BYTES: usize = 64;

/// The hash of a request with the retry bit cleared (FNV-1a over the first [`FP_BYTES`] bytes and the length).
pub fn fingerprint(msg: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |b: u8| {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for (i, &b) in msg.iter().take(FP_BYTES).enumerate() {
        eat(if i == 5 { b & 0x7f } else { b });
    }
    for b in (msg.len() as u64).to_le_bytes() {
        eat(b);
    }
    h
}

/// The key of a request of a known operation (`class` says how an operation is made safe to repeat); `None` for an operation the
/// protocol does not have (or a message too short to be a request).
pub fn key_for(msg: &[u8], class: fn(u16) -> Option<Retry>) -> Option<Key> {
    let op = op_of(msg)?;
    let class = class(op)?;
    Some(Key {
        id: rd_u32(msg, 0)?,
        retry: is_retry(msg),
        track: class == Retry::Id,
        fp: fingerprint(msg),
    })
}

/// Look an operation up in a protocol's `REQUESTS` table.
pub fn class_in(table: &[(&str, u16, Retry)], op: u16) -> Option<Retry> {
    table.iter().find(|r| r.1 == op).map(|r| r.2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_and_clear_round_trip() {
        let mut m = alloc::vec![1, 0, 0, 0, 9, 0, 0, 0, 7];
        let before = m.clone();
        let fp = fingerprint(&m);
        assert!(!is_retry(&m));
        mark(&mut m);
        assert!(is_retry(&m));
        assert_eq!(op_of(&m), Some(9));
        assert_eq!(fingerprint(&m), fp, "the hash ignores the retry bit");
        clear(&mut m);
        assert_eq!(m, before);
    }

    #[test]
    fn fingerprint_tells_requests_apart() {
        let a = [1, 0, 0, 0, 9, 0, 0, 0];
        let b = [1, 0, 0, 0, 9, 0, 1, 0];
        let c = [1, 0, 0, 0, 9, 0, 0, 0, 0];
        assert_ne!(fingerprint(&a), fingerprint(&b));
        assert_ne!(fingerprint(&a), fingerprint(&c));
    }

    #[test]
    fn short_messages_have_no_key() {
        fn all(_: u16) -> Option<Retry> {
            Some(Retry::Id)
        }
        assert_eq!(key_for(&[1, 0, 0, 0, 1], all), None);
        assert!(key_for(&[1, 0, 0, 0, 1, 0], all).is_some());
        fn none(_: u16) -> Option<Retry> {
            None
        }
        assert_eq!(key_for(&[1, 0, 0, 0, 1, 0], none), None);
    }
}
