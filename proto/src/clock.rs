//! The wall-clock service (`/svc/clock`, FS-SPEC section 7): ask for the time, get UTC nanoseconds since the epoch and how far
//! to trust them. Request: `txid u32 | op u16 | 0 u16`. Reply: `txid u32 | status i32 | nanoseconds u64 | quality u8 | 0 u8 x 7`.
use crate::{new_buf, rd_u16, rd_u32, rd_u64, Enc};
use falloc::{FVec, NoMemory};

pub const OP_NOW: u16 = 1;
/// `clock_settime` (SGN5): `txid u32 | op u16 | 0 u16 | nanoseconds u64`. The connection must have been opened with the WRITE right.
pub const OP_SET: u16 = 2;
pub const REQUEST_LEN: usize = 8;
pub const SET_LEN: usize = 16;
/// The bit of the clock step event that is set at each step (one of `abi::signals::USER_MASK`; nobody clears it: a waiter binds EDGE).
pub const STEP_SIGNAL: u32 = 1 << 24;
pub const REPLY_LEN: usize = 24;

pub mod status {
    pub const OK: i32 = 0;
    pub const BAD_REQUEST: i32 = 1;
    /// The connection was not opened with the right to set the clock.
    pub const DENIED: i32 = 2;
}

/// How far to trust the time (mirrors `clockmodel::Quality`).
pub mod quality {
    /// No source: the time counts from the epoch at boot.
    pub const UNSET: u8 = 0;
    /// Read from a hardware clock.
    pub const FROM_RTC: u8 = 1;
    /// Set by a time-synchronisation client (none yet).
    pub const SYNCED: u8 = 2;
}

pub fn encode_now(txid: u32) -> Result<FVec<u8>, NoMemory> {
    new_buf(|out| encode_now_into(out, txid))
}

/// [`encode_now`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_now_into(out: &mut FVec<u8>, txid: u32) -> Result<(), NoMemory> {
    let mut e = Enc::new(out, REQUEST_LEN)?;
    e.u32(txid).u16(OP_NOW).u16(0);
    e.done()
}

/// What a request asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    Now,
    Set(u64),
}

pub fn set_bytes(txid: u32, nanos: u64) -> [u8; SET_LEN] {
    let mut b = [0u8; SET_LEN];
    b[0..4].copy_from_slice(&txid.to_le_bytes());
    b[4..6].copy_from_slice(&OP_SET.to_le_bytes());
    b[8..16].copy_from_slice(&nanos.to_le_bytes());
    b
}

/// `Ok((txid, request))` for a well-formed one; `Err(Some(txid))` for a malformed request that had one.
pub fn decode_request(b: &[u8]) -> Result<(u32, Request), Option<u32>> {
    let txid = rd_u32(b, 0);
    let Some(t) = txid else {
        return Err(None);
    };
    if rd_u16(b, 6) != Some(0) {
        return Err(txid);
    }
    match (rd_u16(b, 4), b.len()) {
        (Some(OP_NOW), REQUEST_LEN) => Ok((t, Request::Now)),
        (Some(OP_SET), SET_LEN) => rd_u64(b, 8).map(|n| (t, Request::Set(n))).ok_or(txid),
        _ => Err(txid),
    }
}

pub fn encode_reply(txid: u32, status: i32, nanos: u64, quality: u8) -> Result<FVec<u8>, NoMemory> {
    FVec::try_from_slice(&reply_bytes(txid, status, nanos, quality))
}

/// [`encode_reply`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_reply_into(
    out: &mut FVec<u8>,
    txid: u32,
    status: i32,
    nanos: u64,
    quality: u8,
) -> Result<(), NoMemory> {
    out.try_reserve_exact(REPLY_LEN)?;
    out.try_extend_from_slice(&reply_bytes(txid, status, nanos, quality))
}

/// The bytes of [`encode_reply`], with no allocation.
pub fn reply_bytes(txid: u32, status: i32, nanos: u64, quality: u8) -> [u8; REPLY_LEN] {
    let mut b = [0u8; REPLY_LEN];
    b[0..4].copy_from_slice(&txid.to_le_bytes());
    b[4..8].copy_from_slice(&status.to_le_bytes());
    b[8..16].copy_from_slice(&nanos.to_le_bytes());
    b[16] = quality;
    b
}

/// `(txid, status, nanoseconds, quality)`.
pub fn decode_reply(b: &[u8]) -> Option<(u32, i32, u64, u8)> {
    if b.len() != REPLY_LEN || b[17..].iter().any(|&x| x != 0) {
        return None;
    }
    Some((rd_u32(b, 0)?, rd_u32(b, 4)? as i32, rd_u64(b, 8)?, b[16]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_replies_round_trip() {
        assert_eq!(encode_now(7).unwrap().to_vec(), [7, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(
            decode_request(&encode_now(7).unwrap()),
            Ok((7, Request::Now))
        );
        assert_eq!(decode_request(&set_bytes(8, 99)), Ok((8, Request::Set(99))));
        assert_eq!(decode_request(&set_bytes(8, 99)[..15]), Err(Some(8)));
        assert_eq!(decode_request(&[5, 0, 0, 0, 9, 0, 0, 0]), Err(Some(5)));
        assert_eq!(decode_request(&[5, 0, 0, 0, 1, 0, 1, 0]), Err(Some(5)));
        assert_eq!(decode_request(&[1, 2]), Err(None));
        let r = encode_reply(9, status::OK, 1_700_000_000_000_000_000, quality::FROM_RTC)
            .unwrap()
            .to_vec();
        assert_eq!(r.len(), REPLY_LEN);
        assert_eq!(
            decode_reply(&r),
            Some((9, 0, 1_700_000_000_000_000_000, quality::FROM_RTC))
        );
        assert_eq!(decode_reply(&r[..23]), None);
        let mut bad = r.clone();
        bad[20] = 1;
        assert_eq!(decode_reply(&bad), None);
    }

    #[test]
    fn every_truncation_is_refused_not_misread() {
        let m = encode_now(1).unwrap().to_vec();
        for n in 0..m.len() {
            assert!(decode_request(&m[..n]).is_err());
        }
    }
}
