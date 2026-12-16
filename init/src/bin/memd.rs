//! `memd`: the memory policy (T322, OD236 (4), OD252; the protocol and the decisions are `proto::memd`, host-tested). It holds the kernel's memory-pressure
//! object. On LOW it asks every registered **pager** to trim its cache; on CRITICAL it asks them to give every clean page back and, if the level holds,
//! ends **one job that `init`'s manifest marked `oom: kill`**, the largest by committed pages, then waits for the level to leave CRITICAL (or a settle
//! time) before another. A job that was not marked is never ended: by default the system behaves as NT does and a commit that does not fit is refused.
//!
//! Who may do what is decided by how a connection was made (`proto::memd`): `MemdControl` is `init`'s alone and the only way to mark a job; `MemdAttach`
//! is the session manager's, to open a session's scope (its job, for the figures `free` and `/proc/meminfo` show; the forwarded opens of that scope's
//! `/svc/memd`; and, if `init`'s manifest policy honours offers, the job the session offers for marking); a forwarded open is a client that may register
//! as a pager, report what it holds and read its own scope's figures. `memd` never waits for a pager: a notice is a message in the runtime's held-reply
//! queue, and a pager that does not answer is only a pager that did not trim.
//!
//! Handles: `Resource` (the root resource, to make the pressure object), `MemdControl`, `MemdAttach`.
//! Every decision is logged as one structured line (`memd: ...`) unless the parent asked for quiet (`QUIET=1`).
#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;
use proto::memd::{self as pm, Act, Job, Level, Reactor, Stat};
use proto::startup::Role;
use rt::abi::rights::{JobRights, Rights};
use rt::abi::signals;
use rt::service::{self, Core, Sent, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::{AccountId, Limits};

static QUIET: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
macro_rules! say {
    ($($a:tt)*) => {
        if !QUIET.load(core::sync::atomic::Ordering::Relaxed) {
            rt::println!($($a)*);
        }
    };
}

/// The port key of the pressure object (the top bit: the runtime's keys count up from 1).
const PRESSURE_KEY: u64 = 1 << 63;
const LEVELS: u32 = signals::PRESSURE_NORMAL | signals::PRESSURE_LOW | signals::PRESSURE_CRITICAL;
/// The most jobs marked, scopes and pagers at once.
const MAX_MARKS: usize = 64;
const MAX_SCOPES: usize = 64;
const MAX_PAGERS: usize = 256;
/// What one scope (one session) may hold, so that one session cannot take the tables from the others: client connections and pagers.
const MAX_CLIENTS_PER_SCOPE: u32 = 8;
const MAX_PAGERS_PER_SCOPE: usize = 4;
/// The exit code a job ended by `memd` is given.
const OOM_EXIT: i32 = -137;

const POOL: Limits = Limits {
    conns: 1024,
    held_bytes: 1536 * 1024,
    inflight: 1024,
    stream_bytes: 0,
    file_bytes: u32::MAX,
};

#[derive(Clone, Copy)]
enum Class {
    Control,
    Attach,
    /// A scope's listener: the registry forwards the opens of `/svc/memd` of one session to it.
    Listener(u32),
    Client(u32),
}

struct Conn {
    class: Class,
    account: Option<AccountId>,
    /// The pages this pager holds (it registered with `OP_PAGER`), and whether a notice is waiting for its answer.
    pager: Option<u64>,
    noticed: bool,
}

struct Scope {
    id: u32,
    /// The session's job (INSPECT): the figures of its memory.
    job: u64,
    /// The scope's listener is still open, and how many client connections it has made.
    listening: bool,
    clients: u32,
    /// What this scope's pagers and offered job account for (a session's `OP_STAT` shows these, never the machine's).
    trims: u64,
    released: u64,
    kills: u64,
    last_victim: u64,
}

struct Mark {
    job: u64,
    koid: u64,
    /// The scope that offered it (none: `init` marked it on the control connection).
    scope: Option<u32>,
}

struct Memd {
    core: Core<Conn>,
    pressure: u64,
    /// The level the port's binding waits to leave.
    bound: Level,
    reactor: Reactor,
    scopes: Vec<Scope>,
    next_scope: u32,
    marks: Vec<Mark>,
    /// The keys of the connections registered as pagers.
    pagers: Vec<u64>,
    honor_offers: bool,
    trims: u64,
    released: u64,
    kills: u64,
    last_victim: u64,
}

fn signal_level(sig: u32) -> Level {
    if sig & signals::PRESSURE_CRITICAL != 0 {
        Level::Critical
    } else if sig & signals::PRESSURE_LOW != 0 {
        Level::Low
    } else {
        Level::Normal
    }
}

fn level_bit(l: Level) -> u32 {
    match l {
        Level::Normal => signals::PRESSURE_NORMAL,
        Level::Low => signals::PRESSURE_LOW,
        Level::Critical => signals::PRESSURE_CRITICAL,
    }
}

fn level_name(l: Level) -> &'static str {
    match l {
        Level::Normal => "normal",
        Level::Low => "low",
        Level::Critical => "critical",
    }
}

impl Memd {
    fn level(&self) -> Level {
        signal_level(sys::object_signals(self.pressure).a1 as u32)
    }

    /// Wait for a level other than `l`.
    fn bind_away_from(&mut self, l: Level) {
        let port = self.core.port();
        sys::port_unbind(port, PRESSURE_KEY);
        sys::port_bind(port, self.pressure, LEVELS & !level_bit(l), PRESSURE_KEY);
        self.bound = l;
    }

    fn reply(&mut self, key: u64, txid: u32, status: i32, payload: &[u8]) {
        let _ = self
            .core
            .send(key, pm::encode_reply(txid, status, payload), None);
    }

    /// A marked job that has ended some other way (its limits are zeroed when a job is killed, and nothing can be charged to a job like that) is no longer a mark.
    fn prune_marks(&mut self) {
        let mut j = 0;
        while j < self.marks.len() {
            let r = sys::job_usage(self.marks[j].job, sys::Reading::Pages);
            if r.status != 0 || r.a2 == 0 {
                let m = self.marks.remove(j);
                sys::handle_close(m.job);
            } else {
                j += 1;
            }
        }
    }

    fn jobs(&self) -> Vec<Job> {
        self.marks
            .iter()
            .map(|m| Job {
                koid: m.koid,
                pages: sys::job_usage(m.job, sys::Reading::Pages).a1 as u64,
                marked: true,
            })
            .collect()
    }

    /// Look at the level and the clock and do what the reactor says.
    fn evaluate(&mut self) {
        let level = self.level();
        if level != self.bound {
            self.bind_away_from(level);
        }
        let now = sys::clock_get();
        self.prune_marks();
        for _ in 0..8 {
            let jobs = self.jobs();
            let victim = pm::choose_victim(&jobs);
            match self.reactor.step(now, level, victim.is_some()) {
                None => break,
                Some(Act::Trim(l)) => self.trim_all(l),
                Some(Act::Kill) => {
                    if let Some(i) = victim {
                        self.kill(jobs[i], level);
                    }
                    self.reactor.killed(now);
                }
            }
        }
    }

    /// A notice to every registered pager.
    fn trim_all(&mut self, level: Level) {
        let keys: Vec<u64> = self.pager_keys();
        let mut sent = 0u64;
        for k in &keys {
            // (flushed here: inside a request a reply is kept back, and what was counted as sent must be what went; a write that failed closed the
            // connection)
            let sent_to = self.core.send(*k, pm::encode_notice(level), None);
            self.core.flush();
            match sent_to {
                Sent::Closed => {}
                _ if !self.core.has_conn(*k) => {}
                _ => {
                    sent += 1;
                    let mut of = None;
                    if let Some(c) = self.core.conn_mut(*k) {
                        c.noticed = true;
                        if let Class::Client(s) = c.class {
                            of = Some(s);
                        }
                    }
                    if let Some(i) = of.and_then(|s| self.scope_index(s)) {
                        self.scopes[i].trims += 1;
                    }
                }
            }
        }
        self.trims += sent;
        say!("memd: trim level={} pagers={}", level_name(level), sent);
    }

    fn pager_keys(&self) -> Vec<u64> {
        // (the runtime has no iterator over connections; the pagers are found by the keys they registered under)
        self.pagers.to_vec()
    }

    fn kill(&mut self, victim: Job, level: Level) {
        let Some(at) = self.marks.iter().position(|m| m.koid == victim.koid) else {
            return;
        };
        let m = self.marks.remove(at);
        let r = sys::job_kill(m.job, OOM_EXIT);
        self.kills += 1;
        self.last_victim = victim.koid;
        if let Some(i) = m.scope.and_then(|s| self.scope_index(s)) {
            self.scopes[i].kills += 1;
            self.scopes[i].last_victim = victim.koid;
        }
        say!(
            "memd: oom-kill job={} pages={} level={} status={}",
            victim.koid,
            victim.pages,
            level_name(level),
            r.status
        );
        sys::handle_close(m.job);
    }

    fn scope_index(&self, id: u32) -> Option<usize> {
        self.scopes.iter().position(|s| s.id == id)
    }

    fn drop_scope_if_done(&mut self, id: u32) {
        let Some(i) = self.scope_index(id) else {
            return;
        };
        if self.scopes[i].listening || self.scopes[i].clients > 0 {
            return;
        }
        let s = self.scopes.remove(i);
        sys::handle_close(s.job);
        // what the scope offered goes with it: a mark is only as long as the session that made it
        let mut j = 0;
        while j < self.marks.len() {
            if self.marks[j].scope == Some(id) {
                let m = self.marks.remove(j);
                sys::handle_close(m.job);
            } else {
                j += 1;
            }
        }
    }

    /// A handle narrowed to `rights` (the request's handle is closed whichever way this goes): `None` if it lacks one of them or is not a job.
    fn narrow_job(h: u64, rights: u32) -> Option<u64> {
        let d = sys::handle_duplicate(h, rights);
        sys::handle_close(h);
        if d.status != 0 {
            return None;
        }
        let d = d.a1 as u64;
        // (a handle to anything but a job fails here)
        if sys::job_usage(d, sys::Reading::Processes).status != 0 {
            sys::handle_close(d);
            return None;
        }
        Some(d)
    }

    fn add_mark(&mut self, job: u64, scope: Option<u32>) -> bool {
        let koid = sys::koids(job).a1 as u64;
        if self.marks.iter().any(|m| m.koid == koid) {
            sys::handle_close(job);
            return true;
        }
        if self.marks.len() >= MAX_MARKS {
            sys::handle_close(job);
            return false;
        }
        say!("memd: mark job={koid}");
        self.marks.push(Mark { job, koid, scope });
        true
    }

    /// The figures of a scope (a session's connection) or, for `init`'s control connection (`None`), the machine-wide ones: a session never sees another's.
    fn stat_for(&self, scope: Option<u32>) -> Stat {
        // (QDEF1: the limit in force, which is the machine's commit limit for a job none of whose chain has one; `init`'s connection, which is no scope,
        // shows the machine itself)
        let (committed, limit) = match scope.and_then(|s| self.scope_index(s)) {
            Some(i) => {
                let used = sys::job_usage(self.scopes[i].job, sys::Reading::Pages);
                let force = sys::job_usage(self.scopes[i].job, sys::Reading::PagesInForce);
                (used.a1 as u64, force.a1 as u64)
            }
            None => sys::machine().map_or((0, u64::MAX), |m| {
                (m.commit_limit.saturating_sub(m.commit_room), m.commit_limit)
            }),
        };
        let mine = |c: &Conn| match scope {
            Some(s) => matches!(c.class, Class::Client(t) if t == s),
            None => true,
        };
        let pagers = self
            .pagers
            .iter()
            .filter_map(|k| self.core.conn(*k))
            .filter(|c| mine(c));
        let (mut cache_pages, mut n) = (0u64, 0u64);
        for c in pagers {
            cache_pages = cache_pages.saturating_add(c.pager.unwrap_or(0));
            n += 1;
        }
        let sc = scope
            .and_then(|s| self.scope_index(s))
            .map(|i| &self.scopes[i]);
        let marks = self
            .marks
            .iter()
            .filter(|m| scope.is_none() || m.scope == scope)
            .count() as u64;
        Stat {
            level: self.level(),
            committed,
            limit,
            cache_pages,
            swap_total: 0,
            swap_free: 0,
            trims: sc.map_or(self.trims, |s| s.trims),
            released: sc.map_or(self.released, |s| s.released),
            kills: sc.map_or(self.kills, |s| s.kills),
            last_victim: sc.map_or(self.last_victim, |s| s.last_victim),
            marks,
            pagers: n,
        }
    }

    /// A forwarded open of a scope's `/svc/memd`: the client's endpoint becomes a connection in an account of its own.
    fn forwarded_open(&mut self, scope: u32, msg: &[u8], hs: &[u64]) {
        let ok = proto::file::decode_request(msg)
            .is_ok_and(|r| r.op == proto::file::op::OPEN && r.payload.is_empty())
            && hs.len() == 1;
        if !ok {
            for &h in hs {
                sys::handle_close(h);
            }
            return;
        }
        let full = self
            .scope_index(scope)
            .is_none_or(|i| self.scopes[i].clients >= MAX_CLIENTS_PER_SCOPE);
        if full {
            sys::handle_close(hs[0]);
            return;
        }
        let limits = Limits {
            conns: 1,
            held_bytes: 2048,
            inflight: 2,
            stream_bytes: 0,
            file_bytes: u32::MAX,
        };
        let Ok(account) = self.core.accounts().open(svc::ROOT, limits) else {
            sys::handle_close(hs[0]);
            return;
        };
        let conn = Conn {
            class: Class::Client(scope),
            account: Some(account),
            pager: None,
            noticed: false,
        };
        match self.core.add_conn(hs[0], account, conn) {
            Some(_) => {
                if let Some(i) = self.scope_index(scope) {
                    self.scopes[i].clients += 1;
                }
            }
            None => {
                sys::handle_close(hs[0]);
                let _ = self.core.accounts().close(account);
            }
        }
    }
}

impl Service for Memd {
    type Conn = Conn;

    fn core(&mut self) -> &mut Core<Conn> {
        &mut self.core
    }

    fn request_key(&mut self, key: u64, msg: &[u8]) -> Option<proto::retry::Key> {
        // (a scope's listener carries forwarded opens, not requests of this protocol)
        if self
            .core
            .conn(key)
            .is_some_and(|c| matches!(c.class, Class::Listener(_)))
        {
            return None;
        }
        pm::request_key(msg)
    }

    fn request(&mut self, key: u64, msg: &[u8], hs: &[u64]) {
        let Some(class) = self.core.conn(key).map(|c| c.class) else {
            for &h in hs {
                sys::handle_close(h);
            }
            return;
        };
        if let Class::Listener(scope) = class {
            return self.forwarded_open(scope, msg, hs);
        }
        let req = match pm::decode_request(msg) {
            Ok(r) => r,
            Err(t) => {
                for &h in hs {
                    sys::handle_close(h);
                }
                match t {
                    Some(t) => self.reply(key, t, pm::status::BAD_REQUEST, &[]),
                    None => self.core.violation(key),
                }
                return;
            }
        };
        let txid = req.txid;
        // the handles each operation takes; any other message that comes with handles is refused, and they are closed
        let takes = match req.op {
            pm::OP_MARK => 1..=1,
            pm::OP_SCOPE => 2..=3,
            _ => 0..=0,
        };
        let allowed = matches!(
            (class, req.op),
            (Class::Control, pm::OP_MARK | pm::OP_POLICY | pm::OP_STAT)
                | (Class::Attach, pm::OP_SCOPE)
                | (Class::Client(_), pm::OP_PAGER | pm::OP_REPORT | pm::OP_STAT)
        );
        if !allowed || !takes.contains(&hs.len()) {
            for &h in hs {
                sys::handle_close(h);
            }
            let st = if allowed {
                pm::status::BAD_REQUEST
            } else {
                pm::status::DENIED
            };
            return self.reply(key, txid, st, &[]);
        }
        let word = |p: &[u8]| -> Option<u64> { Some(u64::from_le_bytes(p.try_into().ok()?)) };
        match req.op {
            pm::OP_MARK => {
                let st = match Self::narrow_job(hs[0], Rights::INSPECT.0 | JobRights::KILL.bits()) {
                    Some(j) if self.add_mark(j, None) => pm::status::OK,
                    Some(_) => pm::status::NO_ROOM,
                    None => pm::status::BAD_HANDLE,
                };
                self.reply(key, txid, st, &[]);
                // (`evaluate` may kill a job: the client has its answer first)
                self.core.flush();
                self.evaluate();
            }
            pm::OP_POLICY => {
                if let [flags] = req.payload {
                    self.honor_offers = flags & pm::HONOR_OFFERS != 0;
                    say!("memd: policy honor-offers={}", u8::from(self.honor_offers));
                    self.reply(key, txid, pm::status::OK, &[]);
                } else {
                    self.reply(key, txid, pm::status::BAD_REQUEST, &[]);
                }
            }
            pm::OP_SCOPE => self.open_scope(key, txid, req.payload, hs),
            pm::OP_PAGER => match word(req.payload) {
                Some(pages) => {
                    let Class::Client(scope) = class else { return };
                    let already = self.core.conn(key).is_some_and(|c| c.pager.is_some());
                    let in_scope = self
                        .pagers
                        .iter()
                        .filter_map(|k| self.core.conn(*k))
                        .filter(|c| matches!(c.class, Class::Client(t) if t == scope))
                        .count();
                    if !already
                        && (self.pagers.len() >= MAX_PAGERS || in_scope >= MAX_PAGERS_PER_SCOPE)
                    {
                        return self.reply(key, txid, pm::status::NO_ROOM, &[]);
                    }
                    if let Some(c) = self.core.conn_mut(key) {
                        c.pager = Some(pages);
                    }
                    if !already {
                        self.pagers.push(key);
                    }
                    self.reply(key, txid, pm::status::OK, &[]);
                    // a pager that registers while the level is bad is asked at once
                    let level = self.level();
                    if level != Level::Normal {
                        let _ = self.core.send(key, pm::encode_notice(level), None);
                        if let Some(c) = self.core.conn_mut(key) {
                            c.noticed = true;
                        }
                        self.trims += 1;
                        if let Some(i) = self.scope_index(scope) {
                            self.scopes[i].trims += 1;
                        }
                    }
                }
                None => self.reply(key, txid, pm::status::BAD_REQUEST, &[]),
            },
            pm::OP_REPORT => match word(req.payload) {
                Some(pages) => {
                    let Some(c) = self.core.conn_mut(key) else {
                        return;
                    };
                    let Some(old) = c.pager else {
                        return self.reply(key, txid, pm::status::DENIED, &[]);
                    };
                    c.pager = Some(pages);
                    let answered = core::mem::take(&mut c.noticed);
                    let class = c.class;
                    if answered && pages < old {
                        self.released = self.released.saturating_add(old - pages);
                        if let Class::Client(s) = class {
                            if let Some(i) = self.scope_index(s) {
                                self.scopes[i].released =
                                    self.scopes[i].released.saturating_add(old - pages);
                            }
                        }
                        say!("memd: pager={key} released={} held={pages}", old - pages);
                    }
                    self.reply(key, txid, pm::status::OK, &[]);
                }
                None => self.reply(key, txid, pm::status::BAD_REQUEST, &[]),
            },
            _ => {
                let scope = match class {
                    Class::Client(scope) => Some(scope),
                    Class::Control => None,
                    _ => return,
                };
                let s = self.stat_for(scope).encode();
                self.reply(key, txid, pm::status::OK, &s);
            }
        }
    }

    fn closed(&mut self, conn: Conn) {
        if let Some(a) = conn.account {
            let _ = self.core.accounts().close(a);
        }
        match conn.class {
            Class::Listener(s) => {
                if let Some(i) = self.scope_index(s) {
                    self.scopes[i].listening = false;
                }
                self.drop_scope_if_done(s);
            }
            Class::Client(s) => {
                if let Some(i) = self.scope_index(s) {
                    self.scopes[i].clients = self.scopes[i].clients.saturating_sub(1);
                }
                self.drop_scope_if_done(s);
            }
            _ => {}
        }
        // (the registered pagers whose connection is gone)
        let core = &self.core;
        self.pagers.retain(|k| core.has_conn(*k));
    }

    fn other_event(&mut self, key: u64, _observed: u32) {
        if key == PRESSURE_KEY {
            self.evaluate();
        }
    }

    fn next_deadline(&mut self) -> Option<u64> {
        let victim = pm::choose_victim(&self.jobs()).is_some();
        self.reactor.next_wake(sys::clock_get(), victim)
    }

    fn tick(&mut self) {
        // (`evaluate` may kill a job: the last request's client has its answer first)
        self.core.flush();
        // (a timer that fell due; the level's changes arrive as events)
        self.evaluate();
    }
}

impl Memd {
    fn open_scope(&mut self, key: u64, txid: u32, payload: &[u8], hs: &[u64]) {
        let offered = match payload {
            [0] if hs.len() == 2 => false,
            [1] if hs.len() == 3 => true,
            _ => {
                for &h in hs {
                    sys::handle_close(h);
                }
                return self.reply(key, txid, pm::status::BAD_REQUEST, &[]);
            }
        };
        if self.scopes.len() >= MAX_SCOPES {
            for &h in hs {
                sys::handle_close(h);
            }
            return self.reply(key, txid, pm::status::NO_ROOM, &[]);
        }
        let listener = hs[0];
        let Some(job) = Self::narrow_job(hs[1], Rights::INSPECT.0) else {
            sys::handle_close(listener);
            if offered {
                sys::handle_close(hs[2]);
            }
            return self.reply(key, txid, pm::status::BAD_HANDLE, &[]);
        };
        let id = self.next_scope;
        let conn = Conn {
            class: Class::Listener(id),
            account: None,
            pager: None,
            noticed: false,
        };
        if self.core.add_conn(listener, svc::ROOT, conn).is_none() {
            sys::handle_close(listener);
            sys::handle_close(job);
            if offered {
                sys::handle_close(hs[2]);
            }
            return self.reply(key, txid, pm::status::BAD_HANDLE, &[]);
        }
        self.next_scope += 1;
        self.scopes.push(Scope {
            id,
            job,
            listening: true,
            clients: 0,
            trims: 0,
            released: 0,
            kills: 0,
            last_victim: 0,
        });
        let mut marked = 0u8;
        if offered {
            // an offer is honoured only if `init`'s manifest policy says so: otherwise the handle is closed unread
            let off = if self.honor_offers {
                Self::narrow_job(hs[2], Rights::INSPECT.0 | JobRights::KILL.bits())
            } else {
                sys::handle_close(hs[2]);
                None
            };
            if let Some(j) = off {
                if self.add_mark(j, Some(id)) {
                    marked = 1;
                }
            }
        }
        self.reply(key, txid, pm::status::OK, &[marked]);
        self.core.flush();
        self.evaluate();
    }
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    QUIET.store(
        env.var(b"QUIET") == Some(&b"1"[..]),
        core::sync::atomic::Ordering::Relaxed,
    );
    let Some(resource) = env.handle(Role::Resource) else {
        return 3;
    };
    let p = sys::port_create();
    if p.status != 0 {
        return 5;
    }
    let pressure = sys::memory_pressure_create(resource);
    sys::handle_close(resource);
    if pressure.status != 0 {
        return 6;
    }
    let mut d = Memd {
        core: Core::new(p.a1 as u64, POOL, 256, 3, 30_000),
        pressure: pressure.a1 as u64,
        bound: Level::Normal,
        reactor: Reactor::new(),
        scopes: Vec::new(),
        next_scope: 1,
        marks: Vec::new(),
        honor_offers: false,
        trims: 0,
        released: 0,
        kills: 0,
        last_victim: 0,
        pagers: Vec::new(),
    };
    for (role, class) in [
        (Role::MemdControl, Class::Control),
        (Role::MemdAttach, Class::Attach),
    ] {
        if let Some(ch) = env.handle(role) {
            let conn = Conn {
                class,
                account: None,
                pager: None,
                noticed: false,
            };
            if d.core.add_conn(ch, svc::ROOT, conn).is_none() {
                return 9;
            }
        }
    }
    let level = d.level();
    d.bind_away_from(level);
    say!("memd: up level={}", level_name(level));
    d.evaluate();
    service::run(&mut d)
}
