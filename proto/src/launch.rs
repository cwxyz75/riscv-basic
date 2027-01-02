//! The launcher protocol (S4-SPEC section 6): `Spawn` carries the image's extent in a VMO
//! (element 0 of the message's handles) and the startup message to deliver to the child.
//!
//! The image is a VMO, or a **File with EXECUTE** (DL4, OD517): the exec form of the file protocol's `GETVMO` on a connection that has the EXECUTE right. A File
//! without it, whoever made it (any other `GETVMO` answers one), is refused with ACCESS_DENIED.

use crate::Enc;
use crate::{rd_u16, rd_u32, rd_u64, startup};
use falloc::{FVec, NoMemory};

pub const OP_SPAWN: u16 = 1;
/// A `Spawn` whose element 1 is a **bind token** of the process server (SGN6): the launcher makes the program known to `pidd` with it before
/// the program starts, and does not start a program it cannot bind. The startup message's handle indices count from element 2.
pub const OP_SPAWN_BOUND: u16 = 2;
/// A `Spawn` whose element 1 is a **job** (MANAGE and TRANSFER): the program is started in it and no job is made (SGN9: the new image of an
/// `exec` starts in its caller's job). The handle comes back in the reply, moved: after the process on success, alone on a refusal.
pub const OP_SPAWN_IN_JOB: u16 = 3;

/// Handles a `Spawn` may carry: the image VMO plus at most the startup message's.
pub const MAX_HANDLES: usize = abi::limits::MAX_MSG_HANDLES;
pub const HEADER: usize = 28;

/// The allowance of a program (OD247, OD406): the lower of its own (a profile entry's `processes`) and the asker's, if a program is starting it
/// (OD118's rule: a child holds no more than the program that started it). `None` when neither is given: the program has no process limit of its own
/// (its parent's limits apply).
pub fn allowance(own: Option<u16>, asker: Option<u16>) -> Option<u16> {
    match (own, asker) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The limits record of the job the launcher makes for a program (QDEF1, OD406): the first version's eight words (`processes, threads, pages, jobs, objects,
/// ipc bytes, kernel bytes, large pages`) and the creation policy. The program has no limit of its own but the processes its request names (0 names none: the
/// parent's limits apply), and may make no job (`abi::deny::JOB`). Kernel bytes are the derived default, which is none without a page limit (OD213 (8)).
pub fn program_limits(processes: u16) -> ([u64; 8], u64) {
    const NONE: u64 = u64::MAX;
    let procs = if processes == 0 {
        NONE
    } else {
        u64::from(processes)
    };
    (
        [procs, NONE, NONE, NONE, NONE, NONE, 0, NONE],
        abi::deny::JOB,
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spawn<'a> {
    pub txid: u32,
    /// Where the ELF file starts in the image VMO, and its length.
    pub image_offset: u64,
    pub image_len: u64,
    /// How many processes the program's job allows (OD247); 0: none of its own (the parent's limits apply), 1 to 65535: a limit. A wire figure.
    pub processes: u16,
    /// The encoded startup message for the child (`startup::Startup::encode`).
    pub startup: &'a [u8],
    /// Element 1 of the handles is a bind token ([`OP_SPAWN_BOUND`]).
    pub bound: bool,
    /// Element 1 of the handles is a job ([`OP_SPAWN_IN_JOB`]); not with `bound`.
    pub in_job: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchError {
    TooShort,
    BadOp,
    BadImage,
    BadStartup,
    BadLength,
    /// The message could not be built: the heap refused its room (nothing was written).
    NoMemory,
}

impl Spawn<'_> {
    pub fn encode(&self) -> Result<FVec<u8>, LaunchError> {
        let mut out = FVec::new();
        self.encode_into(&mut out)?;
        Ok(out)
    }

    /// [`Spawn::encode`] into a buffer the caller keeps (appended to; any error leaves it as it was).
    pub fn encode_into(&self, out: &mut FVec<u8>) -> Result<(), LaunchError> {
        if self.image_len == 0 || self.image_offset.checked_add(self.image_len).is_none() {
            return Err(LaunchError::BadImage);
        }
        if self.startup.len() > startup::MAX_BYTES {
            return Err(LaunchError::BadStartup);
        }
        let mut e =
            Enc::new(out, HEADER + self.startup.len()).map_err(|_| LaunchError::NoMemory)?;
        e.u32(self.txid)
            .u16(match (self.bound, self.in_job) {
                (true, _) => OP_SPAWN_BOUND,
                (_, true) => OP_SPAWN_IN_JOB,
                _ => OP_SPAWN,
            })
            .u16(self.processes)
            .u64(self.image_offset)
            .u64(self.image_len)
            .u32(self.startup.len() as u32)
            .bytes(self.startup);
        e.done().map_err(|_| LaunchError::NoMemory)
    }
}

pub fn decode_spawn(b: &[u8]) -> Result<Spawn<'_>, LaunchError> {
    if b.len() < HEADER {
        return Err(LaunchError::TooShort);
    }
    if !matches!(
        rd_u16(b, 4),
        Some(OP_SPAWN) | Some(OP_SPAWN_BOUND) | Some(OP_SPAWN_IN_JOB)
    ) {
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
        bound: rd_u16(b, 4) == Some(OP_SPAWN_BOUND),
        in_job: rd_u16(b, 4) == Some(OP_SPAWN_IN_JOB),
    })
}

/// The reply's version (AVR4, OD416, S4-SPEC amendment of 2026-12-16 item 2): 2 gives the asker the program's **job** beside its process. (Version 1, up to
/// AVR3, was `txid:u32, status:i32` with the process handle alone, and has no version word: a reply of that shape is refused.)
pub const REPLY_VERSION: u32 = 3;
/// The length of a reply: `txid:u32, status:i32, version:u32, pid:u32` (version 3, SGN6: the PID the program was bound with; 0 for a start
/// with no bind token).
pub const REPLY_LEN: usize = 16;
/// The handles a reply carries: on success (status 0) the program's process, then the program's job duplicated with MANAGE and TRANSFER only (the asker names
/// it as the payer of what it reads for that program, and closes it when the program is reaped); none for any other status.
pub const REPLY_HANDLES: usize = 2;

/// How many handles a reply of `status` carries.
pub fn reply_handles(status: i32) -> usize {
    if status == 0 {
        REPLY_HANDLES
    } else {
        0
    }
}

/// The launcher's reply: `txid:u32, status:i32, version:u32, pid:u32` (and, on success, the process handle and the program's job in the handle array).
pub fn encode_reply(txid: u32, status: i32) -> Result<FVec<u8>, NoMemory> {
    FVec::try_from_slice(&reply_bytes(txid, status))
}

/// [`encode_reply`] into a buffer the caller keeps (appended to; `NoMemory` leaves it as it was).
pub fn encode_reply_into(out: &mut FVec<u8>, txid: u32, status: i32) -> Result<(), NoMemory> {
    out.try_reserve_exact(REPLY_LEN)?;
    out.try_extend_from_slice(&reply_bytes(txid, status))
}

/// The bytes of [`encode_reply`], with no allocation.
pub fn reply_bytes(txid: u32, status: i32) -> [u8; REPLY_LEN] {
    let mut b = [0u8; REPLY_LEN];
    b[0..4].copy_from_slice(&txid.to_le_bytes());
    b[4..8].copy_from_slice(&status.to_le_bytes());
    b[8..12].copy_from_slice(&REPLY_VERSION.to_le_bytes());
    b
}

/// The bytes of a successful reply that names the program's PID.
pub fn reply_pid_bytes(txid: u32, pid: u32) -> [u8; REPLY_LEN] {
    let mut b = reply_bytes(txid, 0);
    b[12..16].copy_from_slice(&pid.to_le_bytes());
    b
}

/// The PID a reply names (0: none).
pub fn reply_pid(b: &[u8]) -> u32 {
    rd_u32(b, 12).unwrap_or(0)
}

/// A reply's transaction id and status; `None` for one of another length or version (an old launcher's reply is refused).
pub fn decode_reply(b: &[u8]) -> Option<(u32, i32)> {
    if b.len() != REPLY_LEN || rd_u32(b, 8)? != REPLY_VERSION {
        return None;
    }
    Some((rd_u32(b, 0)?, rd_u32(b, 4)? as i32))
}
