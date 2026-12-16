//! The launcher protocol (S4-SPEC section 6): `Spawn` carries the image's extent in a VMO
//! (element 0 of the message's handles) and the startup message to deliver to the child.

use crate::retry::Retry;
use crate::{rd_u16, rd_u32, rd_u64, startup};
use alloc::vec::Vec;

pub const OP_SPAWN: u16 = 1;
/// Every request of the launcher protocol and how it is made safe to repeat after a timeout (OD189, OD193).
pub const REQUESTS: &[(&str, u16, Retry)] = &[("launch::OP_SPAWN", OP_SPAWN, Retry::Id)];

/// How `op` is made safe to repeat (`None`: not an operation).
pub fn retry_class(op: u16) -> Option<Retry> {
    crate::retry::class_in(REQUESTS, op)
}

/// The key a server looks a request up by (see [`crate::retry`]); `track` says whether it needs an id.
pub fn request_key(msg: &[u8]) -> Option<crate::retry::Key> {
    crate::retry::key_for(msg, retry_class)
}

/// Handles a `Spawn` may carry: the image VMO plus at most the startup message's.
pub const MAX_HANDLES: usize = abi::limits::MAX_MSG_HANDLES;
pub const HEADER: usize = 28;

/// The most processes a program's job may hold, and what it holds when the request names no count (OD247). A session profile may lower a program's
/// allowance, never raise it; the launcher clamps what it is asked for to this.
pub const MAX_PROCESSES: u16 = 256;

/// The allowance of a program: the lower of its own (a profile entry's `processes`; none is the default) and the asker's, if a program is
/// starting it (OD118's rule: a child holds no more than the program that started it).
pub fn allowance(own: Option<u16>, asker: Option<u16>) -> u16 {
    let own = own.unwrap_or(MAX_PROCESSES).clamp(1, MAX_PROCESSES);
    own.min(asker.unwrap_or(MAX_PROCESSES))
}

/// The process limit of the job the launcher makes for a request that names `n` (0: the default).
pub fn clamp_processes(n: u16) -> u16 {
    if n == 0 {
        MAX_PROCESSES
    } else {
        n.min(MAX_PROCESSES)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spawn<'a> {
    pub txid: u32,
    /// Where the ELF file starts in the image VMO, and its length.
    pub image_offset: u64,
    pub image_len: u64,
    /// How many processes the program's job allows (OD247); 0: the default, `MAX_PROCESSES`. The launcher clamps it to `MAX_PROCESSES`.
    pub processes: u16,
    /// The encoded startup message for the child (`startup::Startup::encode`).
    pub startup: &'a [u8],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchError {
    TooShort,
    BadOp,
    BadImage,
    BadStartup,
    BadLength,
}

impl Spawn<'_> {
    pub fn encode(&self) -> Result<Vec<u8>, LaunchError> {
        if self.image_len == 0 || self.image_offset.checked_add(self.image_len).is_none() {
            return Err(LaunchError::BadImage);
        }
        if self.startup.len() > startup::MAX_BYTES {
            return Err(LaunchError::BadStartup);
        }
        let mut out = Vec::new();
        out.extend_from_slice(&self.txid.to_le_bytes());
        out.extend_from_slice(&OP_SPAWN.to_le_bytes());
        out.extend_from_slice(&self.processes.to_le_bytes());
        out.extend_from_slice(&self.image_offset.to_le_bytes());
        out.extend_from_slice(&self.image_len.to_le_bytes());
        out.extend_from_slice(&(self.startup.len() as u32).to_le_bytes());
        out.extend_from_slice(self.startup);
        Ok(out)
    }
}

pub fn decode_spawn(b: &[u8]) -> Result<Spawn<'_>, LaunchError> {
    if b.len() < HEADER {
        return Err(LaunchError::TooShort);
    }
    if rd_u16(b, 4) != Some(OP_SPAWN) {
        return Err(LaunchError::BadOp);
    }
    let image_offset = rd_u64(b, 8).ok_or(LaunchError::TooShort)?;
    let image_len = rd_u64(b, 16).ok_or(LaunchError::TooShort)?;
    // (KLIM4: no size of its own: the image is bounded by its VMO, which the launcher checks against `vmo_get_size`)
    if image_len == 0 || image_offset.checked_add(image_len).is_none() {
        return Err(LaunchError::BadImage);
    }
    let slen = rd_u32(b, 24).ok_or(LaunchError::TooShort)? as usize;
    if slen > startup::MAX_BYTES {
        return Err(LaunchError::BadStartup);
    }
    if b.len() - HEADER != slen {
        return Err(LaunchError::BadLength);
    }
    Ok(Spawn {
        txid: rd_u32(b, 0).ok_or(LaunchError::TooShort)?,
        image_offset,
        image_len,
        processes: rd_u16(b, 6).ok_or(LaunchError::TooShort)?,
        startup: &b[HEADER..],
    })
}

/// The launcher's reply: `txid:u32, status:i32` (and the process handle in the handle array
/// on success).
pub fn encode_reply(txid: u32, status: i32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&txid.to_le_bytes());
    out.extend_from_slice(&status.to_le_bytes());
    out
}

pub fn decode_reply(b: &[u8]) -> Option<(u32, i32)> {
    if b.len() != 8 {
        return None;
    }
    Some((rd_u32(b, 0)?, rd_u32(b, 4)? as i32))
}
