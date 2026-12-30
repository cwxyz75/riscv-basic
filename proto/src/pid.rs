//! The process server's protocol (SGN6): what a process, a launcher and `procd` ask `pidd`.
//!
//! **The server knows its caller by the connection the request came on.** No message carries a PID as proof: a PID in a request names a
//! target, and the answer is as the caller's connection may see it. A request is a `channel_call` of [`REQUEST_BYTES`] bytes (`REAP`
//! alone is written and not answered). **The client makes the channels** a reservation and a viewer need and gives the server its ends,
//! so that the kernel objects are charged to the client.
//!
//! Request: `txid:u32, op:u16, flags:u16, a:u32, b:u32, x:u64 * 3`. Reply: `txid:u32, status:i32, a:u32, b:u32, x:u32 * 4`, then for
//! `PAGE` `a` PIDs, each a `u32`. A refusal for memory or quota may be 8 bytes, the status a kernel status (negative).
//!
//! | op | from | handles | `flags`, `a`, `b`, `x` | reply |
//! |---|---|---|---|---|
//! | `RESERVE` | a process | the server's ends of the child's connection and of the bind token | `flags` | `a`: PID |
//! | `BIND` | a process or a binder | the token, a process handle with KILL, then the strings' VMO if `x[0] > 0` | `a`: argc, `b`: envc, `x[0]`: the strings' bytes | `a`: PID |
//! | `HELLO` | a process | | `flags`; with [`hello::SETS`], `x`: caught, ignored, blocked (as `SETS`, before the answer) | `a`: PID, `b`: parent; `x`: group, session, depth |
//! | `SETS` | a process | | `x`: caught, ignored, blocked | |
//! | `SIGNAL` | a process | | `a`: PID, `b`: signal | `a`: [`disposition`] |
//! | `REAP` | a process | | `a`: PID | none |
//! | `BINDER` | a process | the server's end of a binder's connection | | |
//! | `VIEWER` | a process | the server's end of a viewer's connection | `a`: the PID whose scope it sees | |
//! | `PAGE` | a viewer or a process | | `b`: after this PID, `x[0]`: as scope | `a`: how many; `x[0]`: go on after this (0: done) |
//! | `SUMMARY` | a viewer or a process | | `x[0]`: as scope | `a`: running, `b`: known, `x[0]`: the last PID |
//! | `INFO` | a viewer or a process | | `b`: PID, `x[0]`: as scope | `a`: [`state`], `b`: exit code; `x`: parent, argc, envc, strings' bytes; handles (a viewer's alone): the process (INSPECT), then the strings' VMO if it has strings |
//! | `SCOPE` | a viewer or a process | | `b`: PID, `x[0]`: as scope | `x[0]`, `x[1]`: the PID's scope, low and high |
//!
//! **As scope** (0: the connection's own): look with the narrower view of a scope nested in the connection's (`procd`, for the process a
//! `/proc` connection is tagged with).
//!
//! The strings' VMO holds `argc` arguments and then `envc` environment strings, each a `u32` length and its bytes (the startup message's
//! strings block).

/// The bytes of a request.
pub const REQUEST_BYTES: usize = 40;
/// The bytes of a reply before any PIDs.
pub const REPLY_BYTES: usize = 32;
/// The most PIDs one `PAGE` answers.
pub const PAGE_PIDS: usize = 128;
/// PIDs are below this (the server's `pidtable::PID_LIMIT`).
pub const PID_LIMIT: u32 = 1 << 22;
pub const MAX_REPLY_BYTES: usize = REPLY_BYTES + 4 * PAGE_PIDS;
/// The most handles a request carries (`BIND`).
pub const MAX_HANDLES: usize = 3;

pub mod op {
    pub const RESERVE: u16 = 1;
    pub const BIND: u16 = 2;
    pub const HELLO: u16 = 3;
    pub const SETS: u16 = 4;
    pub const SIGNAL: u16 = 5;
    pub const REAP: u16 = 6;
    pub const BINDER: u16 = 7;
    pub const VIEWER: u16 = 8;
    pub const PAGE: u16 = 9;
    pub const SUMMARY: u16 = 10;
    pub const INFO: u16 = 11;
    pub const SCOPE: u16 = 12;
}

/// The flags of `HELLO`.
pub mod hello {
    /// The request carries the caller's signal sets: a program's start is one call.
    pub const SETS: u16 = 1;
}

/// The flags of `RESERVE` (those of `pidtable`).
pub mod reserve {
    /// A new scope nested in the caller's.
    pub const NEW_SCOPE: u16 = 1;
    /// A `fork`: the child starts with the caller's caught, ignored and blocked sets.
    pub const FORK: u16 = 2;
    /// A new session and process group.
    pub const NEW_SESSION: u16 = 4;
    /// The server reaps it when it ends.
    pub const AUTOREAP: u16 = 8;
}

/// Statuses (0 is success).
pub mod status {
    pub const OK: i32 = 0;
    /// No such process in the caller's view (ESRCH).
    pub const NO_PROCESS: i32 = 1;
    pub const NO_MEMORY: i32 = 2;
    /// A scope deeper than 32.
    pub const TOO_DEEP: i32 = 3;
    /// No PID is free.
    pub const FULL: i32 = 4;
    pub const BAD_REQUEST: i32 = 5;
    /// The handle does not give the right (a process without KILL, a token the server did not make), or the connection may not ask this.
    pub const DENIED: i32 = 6;
}

pub mod disposition {
    pub const EXISTS: u32 = 0;
    pub const IGNORED: u32 = 1;
    /// Caught or blocked: it is pending.
    pub const KEPT: u32 = 2;
    pub const DEFAULT: u32 = 3;
}

pub mod state {
    pub const RUNNING: u32 = 1;
    pub const EXITED: u32 = 2;
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Request {
    pub txid: u32,
    pub op: u16,
    pub flags: u16,
    pub a: u32,
    pub b: u32,
    pub x: [u64; 3],
}

impl Request {
    pub fn new(op: u16) -> Request {
        Request {
            txid: 1,
            op,
            ..Request::default()
        }
    }

    pub fn to_bytes(&self) -> [u8; REQUEST_BYTES] {
        let mut out = [0u8; REQUEST_BYTES];
        out[0..4].copy_from_slice(&self.txid.to_le_bytes());
        out[4..6].copy_from_slice(&self.op.to_le_bytes());
        out[6..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..12].copy_from_slice(&self.a.to_le_bytes());
        out[12..16].copy_from_slice(&self.b.to_le_bytes());
        for (i, x) in self.x.iter().enumerate() {
            out[16 + 8 * i..24 + 8 * i].copy_from_slice(&x.to_le_bytes());
        }
        out
    }

    pub fn decode(b: &[u8]) -> Option<Request> {
        if b.len() != REQUEST_BYTES {
            return None;
        }
        Some(Request {
            txid: crate::rd_u32(b, 0)?,
            op: crate::rd_u16(b, 4)?,
            flags: crate::rd_u16(b, 6)?,
            a: crate::rd_u32(b, 8)?,
            b: crate::rd_u32(b, 12)?,
            x: [
                crate::rd_u64(b, 16)?,
                crate::rd_u64(b, 24)?,
                crate::rd_u64(b, 32)?,
            ],
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reply {
    pub txid: u32,
    pub status: i32,
    pub a: u32,
    pub b: u32,
    pub x: [u32; 4],
}

impl Reply {
    pub fn to_bytes(&self) -> [u8; REPLY_BYTES] {
        let mut out = [0u8; REPLY_BYTES];
        out[0..4].copy_from_slice(&self.txid.to_le_bytes());
        out[4..8].copy_from_slice(&self.status.to_le_bytes());
        out[8..12].copy_from_slice(&self.a.to_le_bytes());
        out[12..16].copy_from_slice(&self.b.to_le_bytes());
        for (i, x) in self.x.iter().enumerate() {
            out[16 + 4 * i..20 + 4 * i].copy_from_slice(&x.to_le_bytes());
        }
        out
    }

    /// A reply, or the 8 bytes of a refusal.
    pub fn decode(b: &[u8]) -> Option<Reply> {
        let txid = crate::rd_u32(b, 0)?;
        let status = crate::rd_u32(b, 4)? as i32;
        if b.len() < REPLY_BYTES {
            return (status != 0).then_some(Reply {
                txid,
                status,
                ..Reply::default()
            });
        }
        let mut x = [0; 4];
        for (i, x) in x.iter_mut().enumerate() {
            *x = crate::rd_u32(b, 16 + 4 * i)?;
        }
        Some(Reply {
            txid,
            status,
            a: crate::rd_u32(b, 8)?,
            b: crate::rd_u32(b, 12)?,
            x,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let r = Request {
            txid: 7,
            op: op::BIND,
            flags: 3,
            a: 4,
            b: 5,
            x: [1, u64::MAX, 3],
        };
        assert_eq!(Request::decode(&r.to_bytes()), Some(r));
        assert_eq!(Request::decode(&r.to_bytes()[1..]), None);
        let p = Reply {
            txid: 7,
            status: 0,
            a: 1,
            b: 2,
            x: [3, 4, 5, 6],
        };
        assert_eq!(Reply::decode(&p.to_bytes()), Some(p));
        assert_eq!(Reply::decode(&p.to_bytes()[..8]), None);
        let mut refused = [0u8; 8];
        refused[4..8].copy_from_slice(&(-5i32).to_le_bytes());
        assert_eq!(Reply::decode(&refused).map(|r| r.status), Some(-5));
    }
}
