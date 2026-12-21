//! The random service (`/svc/random`, S9 step 5): ask for bytes, get bytes from a generator seeded by the entropy device.
//! Request: `txid u32 | op u16 | n u16`. Reply: `txid u32 | status i32 | bytes`.
use crate::{new_buf, rd_u16, rd_u32, Enc};
use falloc::{FVec, NoMemory};

/// Read, and wait for the generator to be seeded if it is not yet: the answer comes when the seed does (NR13). `NOT_SEEDED` answers it only when the generator
/// can never be seeded (no entropy device, or it failed).
pub const OP_READ: u16 = 1;
/// Read without waiting: the generator not being seeded yet is answered `SEEDING` at once (`getrandom(GRND_NONBLOCK)`).
pub const OP_READ_NOWAIT: u16 = 2;
/// The most one request may ask for.
pub const MAX_READ: usize = 4096;
pub const REQUEST_LEN: usize = 8;

pub mod status {
    pub const OK: i32 = 0;
    /// The generator **cannot** be seeded: there is no entropy device, or it failed to answer. Nothing is returned, never a weak value, and the service keeps
    /// answering this (nothing will change): the C library's `EIO`.
    pub const NOT_SEEDED: i32 = 1;
    /// An `OP_READ_NOWAIT` found the generator not seeded yet, with the seed on its way: ask again later (the C library's `EAGAIN`).
    pub const SEEDING: i32 = 4;
    pub const BAD_REQUEST: i32 = 2;
    /// The server's heap could not hold the reply (QDEF0): the server keeps running.
    pub const NO_MEMORY: i32 = 3;
}

pub fn encode_read(txid: u32, n: u16) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_read_into(out, txid, n))
}

/// [`encode_read`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_read_into(out: &mut FVec<u8>, txid: u32, n: u16) -> Result<(), NoMemory> {
    encode(out, txid, OP_READ, n)
}

/// [`encode_read`] that does not wait for the seed.
pub fn encode_read_nowait(txid: u32, n: u16) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_read_nowait_into(out, txid, n))
}

/// [`encode_read_nowait`] into a buffer the caller keeps.
pub fn encode_read_nowait_into(out: &mut FVec<u8>, txid: u32, n: u16) -> Result<(), NoMemory> {
    encode(out, txid, OP_READ_NOWAIT, n)
}

fn encode(out: &mut FVec<u8>, txid: u32, op: u16, n: u16) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, REQUEST_LEN)?;
    e.u32(txid).u16(op).u16(n);
    e.done()
}

/// `Ok((txid, n))`; `Err(Some(txid))` for a malformed request that had one.
pub fn decode_request(b: &[u8]) -> Result<(u32, usize), Option<u32>> {
    let txid = rd_u32(b, 0);
    if b.len() != REQUEST_LEN || !matches!(rd_u16(b, 4), Some(OP_READ | OP_READ_NOWAIT)) {
        return Err(txid);
    }
    match (txid, rd_u16(b, 6)) {
        (Some(t), Some(n)) if (1..=MAX_READ as u16).contains(&n) => Ok((t, usize::from(n))),
        _ => Err(txid),
    }
}

/// Whether a request that `decode_request` accepted is the one that does not wait for the seed.
pub fn is_nowait(b: &[u8]) -> bool {
    rd_u16(b, 4) == Some(OP_READ_NOWAIT)
}

pub fn encode_reply(txid: u32, status: i32, bytes: &[u8]) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_reply_into(out, txid, status, bytes))
}

/// [`encode_reply`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_reply_into(
    out: &mut FVec<u8>,
    txid: u32,
    status: i32,
    bytes: &[u8],
) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, 8 + bytes.len())?;
    e.u32(txid).i32(status).bytes(bytes);
    e.done()
}

/// [`encode_reply`] without an abort: the reply, else the header alone with `NO_MEMORY`, else `None` (the caller ends the connection).
pub fn try_encode_reply(txid: u32, status: i32, bytes: &[u8]) -> Option<FVec<u8>> {
    encode_reply(txid, status, bytes)
        .or_else(|_| encode_reply(txid, status::NO_MEMORY, &[]))
        .ok()
}

pub fn decode_reply(b: &[u8]) -> Option<(u32, i32, &[u8])> {
    Some((rd_u32(b, 0)?, rd_u32(b, 4)? as i32, b.get(8..)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_replies_round_trip() {
        assert_eq!(
            encode_read(7, 32).unwrap().to_vec(),
            [7, 0, 0, 0, 1, 0, 32, 0]
        );
        assert_eq!(
            decode_request(&encode_read(7, 32).unwrap().to_vec()),
            Ok((7, 32))
        );
        assert_eq!(
            decode_request(&encode_read(7, 0).unwrap().to_vec()),
            Err(Some(7))
        );
        assert_eq!(
            decode_request(&encode_read(7, 4097).unwrap().to_vec()),
            Err(Some(7))
        );
        assert_eq!(
            decode_request(&encode_read(7, 4096).unwrap().to_vec()),
            Ok((7, 4096))
        );
        assert_eq!(decode_request(&[1, 2]), Err(None));
        // (NR13: the read that does not wait is an op of its own)
        assert_eq!(
            encode_read_nowait(7, 32).unwrap().to_vec(),
            [7, 0, 0, 0, 2, 0, 32, 0]
        );
        assert_eq!(
            decode_request(&encode_read_nowait(7, 32).unwrap().to_vec()),
            Ok((7, 32))
        );
        assert!(is_nowait(&encode_read_nowait(7, 32).unwrap().to_vec()));
        assert!(!is_nowait(&encode_read(7, 32).unwrap().to_vec()));
        assert_eq!(decode_request(&[5, 0, 0, 0, 9, 0, 1, 0]), Err(Some(5)));
        let r = encode_reply(9, status::OK, b"abc").unwrap().to_vec();
        assert_eq!(decode_reply(&r), Some((9, 0, &b"abc"[..])));
        assert_eq!(decode_reply(&r[..7]), None);
    }

    #[test]
    fn every_truncation_is_refused_not_misread() {
        let m = encode_read(1, 10).unwrap().to_vec();
        for n in 0..m.len() {
            assert!(decode_request(&m[..n]).is_err());
        }
    }
}
