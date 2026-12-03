//! `memd`, the memory policy (T322, OD236 (4), OD252): its wire protocol and its decisions as pure logic.
//!
//! `memd` holds the kernel's memory-pressure object. On LOW it asks the **pagers** that registered with it to trim their caches; on CRITICAL it
//! asks them to give every clean page back and, if the level holds, **ends one job that `init`'s manifest marked `oom: kill`**, the largest by
//! committed pages, one at a time. It never ends a job that was not marked: by default the system behaves as NT does (commits are refused).
//!
//! **Who may say what.** A connection to `memd` has a class, set by how it was made and never by what it asks: the **control** connection is
//! `init`'s alone (a channel `init` makes and holds: `MARK`, `POLICY`), an **attach** connection is the session manager's (`SCOPE`: one session's
//! scope, its job and its listener, and optionally the job its manifest policy lets the session offer for marking), and a **client** connection is
//! one a registry forwarded for `/svc/memd` (`PAGER`, `REPORT`, `STAT`: a pager registers and reports, a reader asks how its session's memory
//! stands). A request of another class is refused (`DENIED`). A client can register no job, mark nothing and see only its own scope.
//!
//! **Framing.** A request is `txid u32 | op u16 | 0 u16 | payload`; a reply is `txid u32 | status i32 | len u32 | payload`. A **notice** (memd to a
//! pager, no request behind it) is a reply with `txid` 0 whose payload is the level that asks for a trim (`1` LOW, `2` CRITICAL).
//! Little endian throughout.

use crate::retry::Retry;
use crate::{rd_u16, rd_u32, rd_u64};
use alloc::vec::Vec;

/// Control (handles: the job to mark, with KILL and INSPECT): mark it `oom: kill`.
pub const OP_MARK: u16 = 1;
/// Control (payload: a flags byte, [`HONOR_OFFERS`]): the manifest's policy.
pub const OP_POLICY: u16 = 2;
/// Attach (handles: the scope's listener, the scope's job with INSPECT, and a job offered for marking if the payload byte says so): one scope.
pub const OP_SCOPE: u16 = 3;
/// Client (payload: the pager's resident cache pages as `u64`): register the connection as a pager that takes trim notices.
pub const OP_PAGER: u16 = 4;
/// Client, a pager (payload: its resident cache pages as `u64`): what it holds now (after a trim, and when it changes much).
pub const OP_REPORT: u16 = 5;
/// Client: the scope's memory (reply payload: a [`Stat`]).
pub const OP_STAT: u16 = 6;

/// Every request of this protocol (OD189, OD193). `MARK` and `SCOPE` carry handles, which a retry does not, so each needs an id the server
/// remembers; the others set a value only their one connection uses, or read.
pub const REQUESTS: &[(&str, u16, Retry)] = &[
    ("memd::OP_MARK", OP_MARK, Retry::Id),
    ("memd::OP_POLICY", OP_POLICY, Retry::Idempotent),
    ("memd::OP_SCOPE", OP_SCOPE, Retry::Id),
    ("memd::OP_PAGER", OP_PAGER, Retry::Idempotent),
    ("memd::OP_REPORT", OP_REPORT, Retry::Idempotent),
    ("memd::OP_STAT", OP_STAT, Retry::ReadOnly),
];

fn retry_class(op: u16) -> Option<Retry> {
    crate::retry::class_in(REQUESTS, op)
}

/// The key a server looks a request up by (see [`crate::retry`]); `track` says whether it needs an id.
pub fn request_key(msg: &[u8]) -> Option<crate::retry::Key> {
    crate::retry::key_for(msg, retry_class)
}

/// The policy flag: honour the jobs the session manager offers through `SCOPE` (`init`'s manifest says `oom: kill` for the session's programs).
pub const HONOR_OFFERS: u8 = 1;

pub mod status {
    pub const OK: i32 = 0;
    pub const BAD_REQUEST: i32 = 1;
    /// The request is of another class of connection than this one.
    pub const DENIED: i32 = 2;
    /// A table is full (marks, scopes, pagers).
    pub const NO_ROOM: i32 = 3;
    /// A handle that came with the request is not what the request needs.
    pub const BAD_HANDLE: i32 = 4;
}

/// The pressure level (`PRESSURE_NORMAL`, `_LOW`, `_CRITICAL`), ordered by how bad it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Normal = 0,
    Low = 1,
    Critical = 2,
}

impl Level {
    pub fn from_u8(v: u8) -> Option<Level> {
        match v {
            0 => Some(Level::Normal),
            1 => Some(Level::Low),
            2 => Some(Level::Critical),
            _ => None,
        }
    }
}

// ---- the decisions -------------------------------------------------------------------------------------------------------------------

/// A job `memd` knows of: its koid, the pages it has committed (the JOB topic's pages) and whether `init`'s manifest marked it `oom: kill`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Job {
    pub koid: u64,
    pub pages: u64,
    pub marked: bool,
}

/// The job to end: **the largest marked job by committed pages, ties by the lowest koid; never an unmarked one**, and none that holds no pages (ending
/// it gives nothing back). Returns its index in `jobs`.
pub fn choose_victim(jobs: &[Job]) -> Option<usize> {
    let mut best: Option<usize> = None;
    for (i, j) in jobs.iter().enumerate() {
        if !j.marked || j.pages == 0 {
            continue;
        }
        let better = match best {
            None => true,
            Some(b) => {
                let k = &jobs[b];
                j.pages > k.pages || (j.pages == k.pages && j.koid < k.koid)
            }
        };
        if better {
            best = Some(i);
        }
    }
    best
}

/// How many clean pages a pager keeps after a trim for `level` when `resident` are held: all at NORMAL, half at LOW, none at CRITICAL (the kernel
/// would take them next, and a pager that gives them back asks nobody to refault the ones that were never used again).
pub fn trim_target(resident: u64, level: Level) -> u64 {
    match level {
        Level::Normal => resident,
        Level::Low => resident / 2,
        Level::Critical => 0,
    }
}

/// How often (ms) a trim is asked again while the level holds.
pub const TRIM_PERIOD: u64 = 1000;
/// How long (ms) the trim at CRITICAL has to give memory back before a job is ended.
pub const TRIM_GRACE: u64 = 200;
/// How long (ms) after ending a job the next may be ended while the level stays CRITICAL (a level that leaves CRITICAL opens the gate at once: the
/// ticket's "one at a time, waiting for NORMAL or LOW"; this bounds the wait for a victim whose memory did not bring the level down).
pub const SETTLE: u64 = 1500;

/// What the reactor says to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Ask every pager to trim for this level.
    Trim(Level),
    /// End the chosen victim (the caller then says so with [`Reactor::killed`]).
    Kill,
}

/// What `memd` does as the level and the clock move: a state machine over the last level seen, the trim and the kill. Pure; time is the caller's.
#[derive(Clone, Debug)]
pub struct Reactor {
    level: Level,
    /// The level and time of the last trim asked.
    trimmed: Option<(Level, u64)>,
    /// When the trim at CRITICAL that opened this stay at CRITICAL was asked.
    critical_since: Option<u64>,
    /// When the last job was ended, and whether the level has left CRITICAL since.
    killed_at: Option<u64>,
    relieved: bool,
}

impl Default for Reactor {
    fn default() -> Self {
        Reactor::new()
    }
}

impl Reactor {
    pub fn new() -> Reactor {
        Reactor {
            level: Level::Normal,
            trimmed: None,
            critical_since: None,
            killed_at: None,
            relieved: true,
        }
    }

    /// The next action for `level` at `now` (ms), or none; call again until none, since a trim and a kill can be due at one instant. `have_victim`: a
    /// marked job with pages is there to end.
    pub fn step(&mut self, now: u64, level: Level, have_victim: bool) -> Option<Act> {
        self.level = level;
        if level != Level::Critical {
            self.critical_since = None;
            if self.killed_at.is_some() {
                self.relieved = true;
            }
        }
        if level == Level::Normal {
            self.trimmed = None;
            return None;
        }
        let due = match self.trimmed {
            Some((l, t)) => l != level || now >= t.saturating_add(TRIM_PERIOD),
            None => true,
        };
        if due {
            self.trimmed = Some((level, now));
            if level == Level::Critical && self.critical_since.is_none() {
                self.critical_since = Some(now);
            }
            return Some(Act::Trim(level));
        }
        if level == Level::Critical && have_victim {
            let since = self.critical_since.unwrap_or(now);
            let gate = match self.killed_at {
                None => true,
                Some(k) => self.relieved || now >= k.saturating_add(SETTLE),
            };
            if now >= since.saturating_add(TRIM_GRACE) && gate {
                return Some(Act::Kill);
            }
        }
        None
    }

    /// A victim was ended at `now`.
    pub fn killed(&mut self, now: u64) {
        self.killed_at = Some(now);
        self.relieved = false;
    }

    /// The time (ms) the reactor wants to be stepped again at if nothing else happens, or none (at NORMAL there is nothing to wait for). Never before
    /// `now`, and a deadline that has passed is not waited for again: the grace and the settle time only matter while they are still to come, and only
    /// if there is a victim they could lead to (a service that asked for the time of a deadline already gone would be woken at once, for ever).
    pub fn next_wake(&self, now: u64, have_victim: bool) -> Option<u64> {
        if self.level == Level::Normal {
            return None;
        }
        let mut at = self.trimmed.map(|(_, t)| t.saturating_add(TRIM_PERIOD));
        let mut soon = |t: u64| {
            if t > now {
                at = Some(at.map_or(t, |a| a.min(t)));
            }
        };
        if self.level == Level::Critical && have_victim {
            if let Some(s) = self.critical_since {
                soon(s.saturating_add(TRIM_GRACE));
            }
            if let Some(k) = self.killed_at {
                if !self.relieved {
                    soon(k.saturating_add(SETTLE));
                }
            }
        }
        at.map(|t| t.max(now))
    }
}

// ---- the wire ------------------------------------------------------------------------------------------------------------------------

/// The bytes of a request.
pub fn encode_request(txid: u32, op: u16, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + payload.len());
    v.extend_from_slice(&txid.to_le_bytes());
    v.extend_from_slice(&op.to_le_bytes());
    v.extend_from_slice(&0u16.to_le_bytes());
    v.extend_from_slice(payload);
    v
}

/// A decoded request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request<'a> {
    pub txid: u32,
    pub op: u16,
    pub payload: &'a [u8],
}

/// `Err(Some(txid))` for a malformed request that had one (an unknown operation, a reserved field set), `Err(None)` for one too short to have one.
pub fn decode_request(b: &[u8]) -> Result<Request<'_>, Option<u32>> {
    let txid = rd_u32(b, 0);
    let (Some(t), Some(op), Some(pad)) = (txid, rd_u16(b, 4), rd_u16(b, 6)) else {
        return Err(txid);
    };
    if pad != 0 || !(OP_MARK..=OP_STAT).contains(&op) {
        return Err(Some(t));
    }
    Ok(Request {
        txid: t,
        op,
        payload: &b[8..],
    })
}

/// The bytes of a reply.
pub fn encode_reply(txid: u32, status: i32, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(12 + payload.len());
    v.extend_from_slice(&txid.to_le_bytes());
    v.extend_from_slice(&status.to_le_bytes());
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(payload);
    v
}

/// A decoded reply (or notice).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply<'a> {
    pub txid: u32,
    pub status: i32,
    pub payload: &'a [u8],
}

pub fn decode_reply(b: &[u8]) -> Option<Reply<'_>> {
    let len = rd_u32(b, 8)? as usize;
    if b.len() != 12usize.checked_add(len)? {
        return None;
    }
    Some(Reply {
        txid: rd_u32(b, 0)?,
        status: rd_u32(b, 4)? as i32,
        payload: &b[12..],
    })
}

/// The message memd sends a pager to ask it to trim for `level`.
pub fn encode_notice(level: Level) -> Vec<u8> {
    encode_reply(0, status::OK, &[level as u8])
}

/// The level a notice asks a trim for (none for a reply that answers a request).
pub fn notice_level(r: &Reply<'_>) -> Option<Level> {
    if r.txid != 0 || r.status != status::OK || r.payload.len() != 1 {
        return None;
    }
    match Level::from_u8(r.payload[0])? {
        Level::Normal => None,
        l => Some(l),
    }
}

/// What `OP_STAT` answers: the level, the scope's committed pages and its limit (`u64::MAX` for none), the cache pages its pagers hold, swap (pages; none
/// until `swapd`, T325), and memd's own counters. All `u64` words. On a session's connection every count is that scope's own (its pagers, the job it
/// offered); on `init`'s control connection they are the machine's (UVI3: a session never sees another's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    pub level: Level,
    pub committed: u64,
    pub limit: u64,
    pub cache_pages: u64,
    pub swap_total: u64,
    pub swap_free: u64,
    /// Trim notices sent, and the pages pagers reported giving back after them.
    pub trims: u64,
    pub released: u64,
    /// Jobs ended, and the koid of the last.
    pub kills: u64,
    pub last_victim: u64,
    /// Jobs marked, and pagers registered.
    pub marks: u64,
    pub pagers: u64,
}

impl Stat {
    pub const WORDS: usize = 12;
    pub const BYTES: usize = Self::WORDS * 8;

    pub fn encode(&self) -> Vec<u8> {
        let w = [
            self.level as u64,
            self.committed,
            self.limit,
            self.cache_pages,
            self.swap_total,
            self.swap_free,
            self.trims,
            self.released,
            self.kills,
            self.last_victim,
            self.marks,
            self.pagers,
        ];
        let mut v = Vec::with_capacity(Self::BYTES);
        for x in w {
            v.extend_from_slice(&x.to_le_bytes());
        }
        v
    }

    pub fn decode(b: &[u8]) -> Option<Stat> {
        if b.len() != Self::BYTES {
            return None;
        }
        let w = |i: usize| rd_u64(b, i * 8);
        Some(Stat {
            level: Level::from_u8(u8::try_from(w(0)?).ok()?)?,
            committed: w(1)?,
            limit: w(2)?,
            cache_pages: w(3)?,
            swap_total: w(4)?,
            swap_free: w(5)?,
            trims: w(6)?,
            released: w(7)?,
            kills: w(8)?,
            last_victim: w(9)?,
            marks: w(10)?,
            pagers: w(11)?,
        })
    }
}
