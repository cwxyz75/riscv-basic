//! The loader-service protocol (DL1, OD423): the channel a dynamic program is handed in its startup message ([`crate::startup::Role::LoaderService`]) and
//! asks its libraries on. Its starter chooses the service, so a program loads exactly what that service serves and needs no `/lib` of its own.
//!
//! * `Load(name)`: the library `name`, a bare file name. An `OK` reply carries **one handle**, the library's image: a File with EXECUTE, or (early boot) the
//!   boot-image VMO, and the image is `len` bytes of it from `offset`, a whole number of pages.
//! * `Clone()`: an `OK` reply carries **one handle**, a new channel of the same service, so that a program can give one to a program it starts.
//!
//! A service answers every request at once: a name it does not serve is `NOT_FOUND`, never a wait (CONCURRENCY.md).
//!
//! Request: `txid u32 | op u16 | 0 u16 | name` (the name for `Load` alone, to the end of the message). Reply: `txid u32 | status i32 | offset u64 | len u64`,
//! with one handle if the status is `OK` and none otherwise.
use crate::{rd_u16, rd_u32, rd_u64, Enc};
use falloc::{FVec, NoMemory};

pub const OP_LOAD: u16 = 1;
pub const OP_CLONE: u16 = 2;
/// Bytes of a request before the name.
pub const HEADER: usize = 8;
/// The longest library name (`NAME_MAX`).
pub const NAME_MAX: usize = 255;
pub const MAX_REQUEST: usize = HEADER + NAME_MAX;
pub const REPLY_LEN: usize = 24;

pub mod status {
    pub const OK: i32 = 0;
    /// The service serves no library of that name.
    pub const NOT_FOUND: i32 = 1;
    pub const BAD_REQUEST: i32 = 2;
    /// The service could not have the memory to answer.
    pub const NO_MEMORY: i32 = 3;
}

/// Whether `name` is a library's name: a bare file name, never a path.
pub fn valid_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX
        && name != b"."
        && name != b".."
        && !name.iter().any(|&c| c == b'/' || c == 0)
}

/// What a request asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request<'a> {
    Load(&'a [u8]),
    Clone,
}

/// Why a request could not be encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    BadName,
    NoMemory,
}

impl From<NoMemory> for EncodeError {
    fn from(_: NoMemory) -> EncodeError {
        EncodeError::NoMemory
    }
}

impl Request<'_> {
    /// Append the request to `out` (which is left as it was on an error).
    pub fn encode_into(&self, out: &mut FVec<u8>, txid: u32) -> Result<(), EncodeError> {
        let (op, name) = match *self {
            Request::Load(n) if valid_name(n) => (OP_LOAD, n),
            Request::Load(_) => return Err(EncodeError::BadName),
            Request::Clone => (OP_CLONE, &[][..]),
        };
        let mut e = Enc::new(out, HEADER + name.len())?;
        e.u32(txid).u16(op).u16(0).bytes(name);
        e.done()?;
        Ok(())
    }
}

/// `Ok((txid, request))` for a well-formed one; `Err(Some(txid))` for a malformed request that had one.
pub fn decode_request(b: &[u8]) -> Result<(u32, Request<'_>), Option<u32>> {
    let txid = rd_u32(b, 0);
    let Some(t) = txid else {
        return Err(None);
    };
    if rd_u16(b, 6) != Some(0) {
        return Err(txid);
    }
    let name = b.get(HEADER..).ok_or(txid)?;
    match rd_u16(b, 4) {
        Some(OP_LOAD) if valid_name(name) => Ok((t, Request::Load(name))),
        Some(OP_CLONE) if name.is_empty() => Ok((t, Request::Clone)),
        _ => Err(txid),
    }
}

/// A reply's bytes. `offset` and `len` are zero but in an `OK` answer to `Load`.
pub fn reply_bytes(txid: u32, status: i32, offset: u64, len: u64) -> [u8; REPLY_LEN] {
    let mut b = [0u8; REPLY_LEN];
    b[0..4].copy_from_slice(&txid.to_le_bytes());
    b[4..8].copy_from_slice(&status.to_le_bytes());
    b[8..16].copy_from_slice(&offset.to_le_bytes());
    b[16..24].copy_from_slice(&len.to_le_bytes());
    b
}

/// What the service answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reply {
    pub status: i32,
    /// `Load`: where the image starts in the handle, and its length.
    pub offset: u64,
    pub len: u64,
}

/// The reply to the request `txid` that asked `asked`, which arrived with `handles` handles; `None` if it is not one (the caller closes what came).
pub fn decode_reply(b: &[u8], txid: u32, asked: Request<'_>, handles: usize) -> Option<Reply> {
    if b.len() != REPLY_LEN || rd_u32(b, 0)? != txid {
        return None;
    }
    let r = Reply {
        status: rd_u32(b, 4)? as i32,
        offset: rd_u64(b, 8)?,
        len: rd_u64(b, 16)?,
    };
    let ok = r.status == status::OK;
    if handles != usize::from(ok) {
        return None;
    }
    let extent = match asked {
        Request::Load(_) if ok => {
            r.len > 0 && r.offset.is_multiple_of(4096) && r.offset.checked_add(r.len).is_some()
        }
        _ => r.offset == 0 && r.len == 0,
    };
    extent.then_some(r)
}
