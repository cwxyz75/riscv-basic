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
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::ops::Bound::{Excluded, Unbounded};
use core::sync::atomic::{AtomicU64, Ordering};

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
    /// `memd`'s memory cannot hold what the request would add (a mark, a scope, a pager, a client): nothing was changed. (There is no count of
    /// any of them to be full.)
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
    let mut best: Option<(usize, Job)> = None;
    for (i, j) in jobs.iter().enumerate() {
        victim_step(&mut best, i, *j);
    }
    best.map(|(i, _)| i)
}

/// One step of [`choose_victim`], for a caller that reads its jobs one at a time (`memd`'s pass over its marks): `best` is the victim so far
/// with the index the caller gave it, and `j` the next job.
pub fn victim_step(best: &mut Option<(usize, Job)>, index: usize, j: Job) {
    if !j.marked || j.pages == 0 {
        return;
    }
    let better = match best {
        None => true,
        Some((_, k)) => j.pages > k.pages || (j.pages == k.pages && j.koid < k.koid),
    };
    if better {
        *best = Some((index, j));
    }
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

    /// The victim pass found nobody to end at `now` (every mark idle or ended): the gate closes as it does after a kill, so the next pass over the
    /// marks comes after [`SETTLE`] or when the level leaves CRITICAL, not on every message.
    pub fn no_victim(&mut self, now: u64) {
        self.killed(now);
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

// ---- the tables ----------------------------------------------------------------------------------------------------------------------

/// What `memd` keeps of one scope (one session): its job's handle, who is attached, what its pagers and marks add up to, and its counters.
/// Handles and accounts are plain numbers here (the book is pure; `memd` owns the system calls).
#[derive(Debug, Clone)]
pub struct Scope {
    job: u64,
    account: u32,
    listening: bool,
    clients: u32,
    /// The koids of the marks this scope offered (`Book::marks` holds them): a scope that goes takes exactly these.
    marks: BTreeSet<u64>,
    /// Kept, not counted: the pagers registered through this scope's clients and the pages they hold.
    pagers: u64,
    cache_pages: u128,
    trims: u64,
    released: u64,
    kills: u64,
    last_victim: u64,
}

impl Scope {
    /// The session's job handle.
    pub fn job(&self) -> u64 {
        self.job
    }

    /// The account `memd` opened for the scope (its clients' accounts are below it).
    pub fn account(&self) -> u32 {
        self.account
    }

    pub fn clients(&self) -> u32 {
        self.clients
    }
}

/// A marked job: its handle and the scope that offered it (none: `init` marked it on the control connection).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub job: u64,
    pub scope: Option<u32>,
}

/// The figures `OP_STAT` shows besides the level and the commit: a scope's own, or the machine's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Figures {
    pub cache_pages: u64,
    pub trims: u64,
    pub released: u64,
    pub kills: u64,
    pub last_victim: u64,
    pub marks: u64,
    pub pagers: u64,
}

/// `memd`'s tables, indexed: scopes by id, marks by the job's koid, pagers by connection key. There is **no count** to fill: scopes and marks
/// come only from trusted callers (the session manager and `init`) and pagers are clients' connections, which their accounts bound; the
/// caller asks its heap before it inserts (`svc::Room`). Every figure `OP_STAT` shows is **kept** as entries come and go, so reading it is a
/// lookup, and what a scope takes with it is its own marks, found in its own set.
#[derive(Debug, Default)]
pub struct Book {
    scopes: BTreeMap<u32, Scope>,
    next_scope: u32,
    marks: BTreeMap<u64, Mark>,
    pagers: BTreeSet<u64>,
    cache_pages: u128,
    trims: u64,
    released: u64,
    kills: u64,
    last_victim: u64,
    /// Entries visited by a walk (a pass over the marks or the pagers, a scope's marks as it goes): the step counts the tests bound. A lookup
    /// in an index is not a visit.
    steps: AtomicU64,
}

fn clamp(v: u128) -> u64 {
    u64::try_from(v).unwrap_or(u64::MAX)
}

impl Book {
    pub fn new() -> Book {
        Book {
            next_scope: 1,
            ..Book::default()
        }
    }

    /// Entries visited by walks so far.
    pub fn steps(&self) -> u64 {
        self.steps.load(Ordering::Relaxed)
    }

    fn visit(&self, n: u64) {
        self.steps.fetch_add(n, Ordering::Relaxed);
    }

    pub fn scopes(&self) -> usize {
        self.scopes.len()
    }

    pub fn marks(&self) -> usize {
        self.marks.len()
    }

    pub fn pagers(&self) -> usize {
        self.pagers.len()
    }

    // ---- scopes

    /// The id the next scope will have (a connection that is made for it needs its id first).
    pub fn next_scope_id(&self) -> u32 {
        self.next_scope
    }

    /// A new scope with the session's `job` handle and the `account` opened for it; its id. The scope is listening.
    pub fn open_scope(&mut self, job: u64, account: u32) -> u32 {
        let id = self.next_scope;
        self.next_scope += 1;
        self.scopes.insert(
            id,
            Scope {
                job,
                account,
                listening: true,
                clients: 0,
                marks: BTreeSet::new(),
                pagers: 0,
                cache_pages: 0,
                trims: 0,
                released: 0,
                kills: 0,
                last_victim: 0,
            },
        );
        id
    }

    pub fn scope(&self, id: u32) -> Option<&Scope> {
        self.scopes.get(&id)
    }

    pub fn client_added(&mut self, id: u32) {
        if let Some(s) = self.scopes.get_mut(&id) {
            s.clients += 1;
        }
    }

    pub fn client_removed(&mut self, id: u32) {
        if let Some(s) = self.scopes.get_mut(&id) {
            s.clients = s.clients.saturating_sub(1);
        }
    }

    /// The scope's listener closed.
    pub fn listener_closed(&mut self, id: u32) {
        if let Some(s) = self.scopes.get_mut(&id) {
            s.listening = false;
        }
    }

    /// Drop the scope if nothing is attached to it (its listener closed and no client is left): its marks go with it (each one's job handle
    /// goes to `close`: a mark is only as long as the session that made it), and its own job handle is returned. The scope's marks are
    /// found in its own set, so the cost is theirs and not the table's.
    pub fn drop_scope_if_done(&mut self, id: u32, mut close: impl FnMut(u64)) -> Option<u64> {
        let s = self.scopes.get(&id)?;
        if s.listening || s.clients > 0 {
            return None;
        }
        let s = self.scopes.remove(&id)?;
        for koid in &s.marks {
            self.visit(1);
            if let Some(m) = self.marks.remove(koid) {
                close(m.job);
            }
        }
        Some(s.job)
    }

    /// How many marks, pagers and scopes there are, and what an entry of each costs a tree: a server asks its heap for the nodes of one more
    /// before it adds one (D20).
    pub fn marks_len(&self) -> usize {
        self.marks.len()
    }

    pub fn pagers_len(&self) -> usize {
        self.pagers.len()
    }

    pub fn scopes_len(&self) -> usize {
        self.scopes.len()
    }

    /// The marks `scope` has offered.
    pub fn scope_marks_len(&self, scope: Option<u32>) -> usize {
        scope
            .and_then(|s| self.scopes.get(&s))
            .map_or(0, |s| s.marks.len())
    }

    pub const MARK_ENTRY: usize = 8 + core::mem::size_of::<Mark>();
    pub const SCOPE_ENTRY: usize = 4 + core::mem::size_of::<Scope>();

    // ---- marks

    /// Mark the job `koid` (its handle `job`), offered by `scope` if any. `false` if that job is marked already (the caller closes its handle).
    pub fn add_mark(&mut self, koid: u64, job: u64, scope: Option<u32>) -> bool {
        if self.marks.contains_key(&koid) {
            return false;
        }
        let scope = scope.filter(|s| self.scopes.contains_key(s));
        if let Some(s) = scope.and_then(|s| self.scopes.get_mut(&s)) {
            s.marks.insert(koid);
        }
        self.marks.insert(koid, Mark { job, scope });
        true
    }

    /// The first mark after `after` (the first of all for `None`), as a cursor: `(koid, mark)`. Each is a visit.
    pub fn next_mark(&self, after: Option<u64>) -> Option<(u64, Mark)> {
        let from = after.map_or(Unbounded, Excluded);
        let r = self.marks.range((from, Unbounded)).next();
        if r.is_some() {
            self.visit(1);
        }
        r.map(|(k, m)| (*k, *m))
    }

    /// Remove the mark `koid` and return its job handle. `killed`: the job was ended by `memd` (the counters and the offering scope's say so);
    /// otherwise it had ended some other way.
    pub fn take_mark(&mut self, koid: u64, killed: bool) -> Option<u64> {
        let m = self.marks.remove(&koid)?;
        if let Some(s) = m.scope.and_then(|s| self.scopes.get_mut(&s)) {
            s.marks.remove(&koid);
            if killed {
                s.kills += 1;
                s.last_victim = koid;
            }
        }
        if killed {
            self.kills += 1;
            self.last_victim = koid;
        }
        Some(m.job)
    }

    /// Does the reactor's step need to read the marked jobs at `level`? Only at CRITICAL with a job marked, where a victim may be chosen: at
    /// NORMAL and at LOW `memd` reads no job at all.
    pub fn needs_jobs(&self, level: Level) -> bool {
        level == Level::Critical && !self.marks.is_empty()
    }

    // ---- pagers

    /// A client connection `key` of `scope` registered as a pager holding `pages` (it held `old` before, if it was a pager already).
    pub fn pager_set(&mut self, scope: u32, key: u64, old: Option<u64>, pages: u64) {
        if old.is_none() {
            self.pagers.insert(key);
            if let Some(s) = self.scopes.get_mut(&scope) {
                s.pagers += 1;
            }
        }
        self.cache_pages = self.cache_pages - u128::from(old.unwrap_or(0)) + u128::from(pages);
        if let Some(s) = self.scopes.get_mut(&scope) {
            s.cache_pages = s.cache_pages - u128::from(old.unwrap_or(0)) + u128::from(pages);
        }
    }

    /// The pager `key` of `scope`, holding `pages`, is gone.
    pub fn pager_gone(&mut self, scope: u32, key: u64, pages: u64) {
        if !self.pagers.remove(&key) {
            return;
        }
        self.cache_pages -= u128::from(pages);
        if let Some(s) = self.scopes.get_mut(&scope) {
            s.pagers = s.pagers.saturating_sub(1);
            s.cache_pages -= u128::from(pages);
        }
    }

    /// The first pager key after `after` (the first of all for `None`): the fan-out of a notice walks the pagers with it, one lookup each, and
    /// holds no list. Each is a visit.
    pub fn pager_after(&self, after: Option<u64>) -> Option<u64> {
        let from = after.map_or(Unbounded, Excluded);
        let r = self.pagers.range((from, Unbounded)).next().copied();
        if r.is_some() {
            self.visit(1);
        }
        r
    }

    // ---- the counters

    /// A trim notice went to a pager of `scope` (`None`: counted for the machine alone).
    pub fn note_trim(&mut self, scope: Option<u32>) {
        self.trims += 1;
        if let Some(s) = scope.and_then(|s| self.scopes.get_mut(&s)) {
            s.trims += 1;
        }
    }

    /// A pager of `scope` gave `pages` back after a notice.
    pub fn note_released(&mut self, scope: Option<u32>, pages: u64) {
        self.released = self.released.saturating_add(pages);
        if let Some(s) = scope.and_then(|s| self.scopes.get_mut(&s)) {
            s.released = s.released.saturating_add(pages);
        }
    }

    /// The figures of `scope`, or the machine's for `None`: kept, so this is a lookup and no more.
    pub fn figures(&self, scope: Option<u32>) -> Figures {
        self.visit(1);
        match scope {
            None => Figures {
                cache_pages: clamp(self.cache_pages),
                trims: self.trims,
                released: self.released,
                kills: self.kills,
                last_victim: self.last_victim,
                marks: self.marks.len() as u64,
                pagers: self.pagers.len() as u64,
            },
            Some(id) => self
                .scopes
                .get(&id)
                .map_or_else(Figures::default, |s| Figures {
                    cache_pages: clamp(s.cache_pages),
                    trims: s.trims,
                    released: s.released,
                    kills: s.kills,
                    last_victim: s.last_victim,
                    marks: s.marks.len() as u64,
                    pagers: s.pagers,
                }),
        }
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

/// [`encode_reply`] without an abort: the reply, else the header alone with `NO_ROOM` (memd's NO_MEMORY: its memory cannot hold what the
/// request would add), else `None` (the caller ends the connection).
pub fn try_encode_reply(
    txid: u32,
    status: i32,
    payload: &[u8],
    reserve: crate::Reserve<'_>,
) -> Option<Vec<u8>> {
    let t = txid.to_le_bytes();
    let full = crate::build(
        &[
            &t,
            &status.to_le_bytes(),
            &(payload.len() as u32).to_le_bytes(),
            payload,
        ],
        reserve,
    );
    full.or_else(|| {
        crate::build(
            &[&t, &status::NO_ROOM.to_le_bytes(), &0u32.to_le_bytes()],
            reserve,
        )
    })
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

/// [`encode_notice`] without an abort: `None` if the reservation is refused (a notice is advisory: the pager is asked at the next pass).
pub fn try_encode_notice(level: Level, reserve: crate::Reserve<'_>) -> Option<Vec<u8>> {
    let t = 0u32.to_le_bytes();
    crate::build(
        &[
            &t,
            &status::OK.to_le_bytes(),
            &1u32.to_le_bytes(),
            &[level as u8],
        ],
        reserve,
    )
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
        self.to_bytes().to_vec()
    }

    /// The same bytes as [`Stat::encode`], with no allocation (a server builds its reply from them without an abort).
    pub fn to_bytes(&self) -> [u8; Self::BYTES] {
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
        let mut v = [0u8; Self::BYTES];
        for (i, x) in w.iter().enumerate() {
            v[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes());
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
