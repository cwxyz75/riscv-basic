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
// (the heap-probe API is deprecated by FA4 (OD422); this server converts in its own ticket, FA6-FA13, and keeps the probes until then)
#![allow(deprecated)]

extern crate alloc;

use proto::memd::{self as pm, Act, Job, Level, Reactor, Stat};
use proto::startup::Role;
use rt::abi::rights::{JobRights, Rights};
use rt::abi::signals;
use rt::service::{self, Core, Req, Sent, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::{AccountId, Limits, Room};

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
// (There is no count of marks, scopes, clients or pagers: scopes and marks come only from trusted callers, a client is one connection of an account
// of its own, and each insert asks the heap for room first; a pager is a registered client, so there are never more than there are clients.)
/// What a scope costs the heap, a mark and a pager's entry in the set (a share of the nodes of the maps, and the key).
const SCOPE_BYTES: usize = 256;
/// The exit code a job ended by `memd` is given.
const OOM_EXIT: i32 = -137;

const POOL: Limits = Limits::NONE;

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
    /// The connection's port key (set once the runtime has given it): a pager is found in the book by it.
    key: u64,
    account: Option<AccountId>,
    /// The pages this pager holds (it registered with `OP_PAGER`), and whether a notice is waiting for its answer.
    pager: Option<u64>,
    noticed: bool,
}

struct Memd {
    core: Core<Conn>,
    pressure: u64,
    /// The level the port's binding waits to leave.
    bound: Level,
    reactor: Reactor,
    /// The scopes, the marks and the pagers, indexed, with the figures `OP_STAT` shows kept (`proto::memd::Book`).
    book: pm::Book,
    honor_offers: bool,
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

    fn reply(&mut self, rq: Req, txid: u32, status: i32, payload: &[u8]) {
        // (built without an abort: a reply that does not fit is NO_ROOM, and if not even that fits the connection ends)
        match pm::try_encode_reply(txid, status, payload) {
            Some(b) => {
                let _ = self.core.reply(rq, b, None);
            }
            None => self.core.close_conn(rq.key),
        }
    }

    /// The pass over the marks that a victim is chosen from, and the only place a mark is found ended: a marked job that has ended some other
    /// way (its limits are zeroed when a job is killed, and nothing can be charged to a job like that) is no longer a mark, and is removed
    /// here, in the same walk. Reads one job per mark; run only at CRITICAL with marks present (`Book::needs_jobs`).
    fn choose_victim(&mut self) -> Option<Job> {
        let mut best: Option<(usize, Job)> = None;
        let mut index = 0;
        let mut at = None;
        while let Some((koid, m)) = self.book.next_mark(at) {
            at = Some(koid);
            let r = sys::job_usage(m.job, sys::Reading::Pages);
            if r.status != 0 || r.a2 == 0 {
                if let Some(h) = self.book.take_mark(koid, false) {
                    sys::handle_close(h);
                }
                continue;
            }
            pm::victim_step(
                &mut best,
                index,
                Job {
                    koid,
                    pages: r.a1 as u64,
                    marked: true,
                },
            );
            index += 1;
        }
        best.map(|(_, j)| j)
    }

    /// Look at the level and the clock and do what the reactor says.
    fn evaluate(&mut self) {
        let level = self.level();
        if level != self.bound {
            self.bind_away_from(level);
        }
        let now = sys::clock_get();
        for _ in 0..8 {
            // (a victim may exist only at CRITICAL with a mark; the jobs are read when the step says to kill, once)
            match self.reactor.step(now, level, self.book.needs_jobs(level)) {
                None => break,
                Some(Act::Trim(l)) => self.trim_all(l),
                Some(Act::Kill) => {
                    match self.choose_victim() {
                        Some(victim) => self.kill(victim, level),
                        // (every mark idle or ended: nothing to end; the gate closes for a settle time, so the marks are not read on every message)
                        None => {
                            self.reactor.no_victim(now);
                            break;
                        }
                    }
                    self.reactor.killed(now);
                }
            }
        }
    }

    /// A notice to every registered pager: one held message each, in key order, found by a cursor (O(pagers) work, and no list).
    fn trim_all(&mut self, level: Level) {
        let mut sent = 0u64;
        let mut at = None;
        while let Some(k) = self.book.pager_after(at) {
            at = Some(k);
            // (flushed here: inside a request a reply is kept back, and what was counted as sent must be what went; a write that failed closed the
            // connection)
            let Ok(notice) = pm::encode_notice(level) else {
                continue;
            };
            let sent_to = self.core.send(k, notice, None);
            self.core.flush();
            match sent_to {
                Sent::Closed => {}
                _ if !self.core.has_conn(k) => {}
                _ => {
                    sent += 1;
                    let mut of = None;
                    if let Some(c) = self.core.conn_mut(k) {
                        c.noticed = true;
                        if let Class::Client(s) = c.class {
                            of = Some(s);
                        }
                    }
                    self.book.note_trim(of);
                }
            }
        }
        say!("memd: trim level={} pagers={}", level_name(level), sent);
    }

    fn kill(&mut self, victim: Job, level: Level) {
        let Some(job) = self.book.take_mark(victim.koid, true) else {
            return;
        };
        let r = sys::job_kill(job, OOM_EXIT);
        say!(
            "memd: oom-kill job={} pages={} level={} status={}",
            victim.koid,
            victim.pages,
            level_name(level),
            r.status
        );
        sys::handle_close(job);
    }

    /// A scope that nothing is attached to goes, with its marks and its job handle.
    fn drop_scope_if_done(&mut self, id: u32) {
        if let Some(job) = self.book.drop_scope_if_done(id, |h| {
            sys::handle_close(h);
        }) {
            sys::handle_close(job);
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

    /// Mark `job` (a handle this function owns). `false` if the heap has no room for the mark: the handle is closed and nothing changed.
    fn add_mark(&mut self, job: u64, scope: Option<u32>) -> bool {
        let koid = sys::koids(job).a1 as u64;
        let nodes = svc::tree_ask(
            &mut service::HeapRoom,
            pm::Book::MARK_ENTRY,
            self.book.marks_len(),
        ) && svc::tree_ask(&mut service::HeapRoom, 8, self.book.scope_marks_len(scope));
        if !nodes {
            sys::handle_close(job);
            return false;
        }
        match self.book.add_mark(koid, job, scope) {
            Ok(true) => {}
            Ok(false) => {
                // (already marked: the second handle is not needed)
                sys::handle_close(job);
                return true;
            }
            Err(_) => {
                sys::handle_close(job);
                return false;
            }
        }
        say!("memd: mark job={koid}");
        true
    }

    /// The figures of a scope (a session's connection) or, for `init`'s control connection (`None`), the machine-wide ones: a session never sees another's.
    fn stat_for(&self, scope: Option<u32>) -> Stat {
        // (QDEF1: the limit in force, which is the machine's commit limit for a job none of whose chain has one; `init`'s connection, which is no scope,
        // shows the machine itself)
        let (committed, limit) = match scope.and_then(|s| self.book.scope(s)) {
            Some(sc) => {
                let used = sys::job_usage(sc.job(), sys::Reading::Pages);
                let force = sys::job_usage(sc.job(), sys::Reading::PagesInForce);
                (used.a1 as u64, force.a1 as u64)
            }
            None => sys::machine().map_or((0, u64::MAX), |m| {
                (m.commit_limit.saturating_sub(m.commit_room), m.commit_limit)
            }),
        };
        // (every figure is kept as entries come and go: a lookup, never a sum over the pagers or the marks)
        let f = self.book.figures(scope);
        Stat {
            level: self.level(),
            committed,
            limit,
            cache_pages: f.cache_pages,
            swap_total: 0,
            swap_free: 0,
            trims: f.trims,
            released: f.released,
            kills: f.kills,
            last_victim: f.last_victim,
            marks: f.marks,
            pagers: f.pagers,
        }
    }

    /// A forwarded open of a scope's `/svc/memd`: the client's endpoint becomes a connection in an account of its own, under the scope's.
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
        let Some(parent) = self.book.scope(scope).map(|s| AccountId(s.account())) else {
            sys::handle_close(hs[0]);
            return;
        };
        let limits = Limits {
            conns: 1,
            held_bytes: 2048,
            inflight: 2,
            stream_bytes: u64::MAX,
            file_bytes: u32::MAX,
        };
        let Ok(account) = self.core.open_account(parent, limits) else {
            sys::handle_close(hs[0]);
            return;
        };
        let conn = Conn {
            class: Class::Client(scope),
            key: 0,
            account: Some(account),
            pager: None,
            noticed: false,
        };
        match self.core.add_conn(hs[0], account, conn) {
            Some(key) => {
                if let Some(c) = self.core.conn_mut(key) {
                    c.key = key;
                }
                self.book.client_added(scope);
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

    fn request(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
        let key = rq.key;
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
                    Some(t) => self.reply(rq, t, pm::status::BAD_REQUEST, &[]),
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
            return self.reply(rq, txid, st, &[]);
        }
        let word = |p: &[u8]| -> Option<u64> { Some(u64::from_le_bytes(p.try_into().ok()?)) };
        match req.op {
            pm::OP_MARK => {
                let st = match Self::narrow_job(hs[0], Rights::INSPECT.0 | JobRights::KILL.bits()) {
                    Some(j) if self.add_mark(j, None) => pm::status::OK,
                    Some(_) => pm::status::NO_ROOM,
                    None => pm::status::BAD_HANDLE,
                };
                self.reply(rq, txid, st, &[]);
                // (`evaluate` may kill a job: the client has its answer first)
                self.core.flush();
                self.evaluate();
            }
            pm::OP_POLICY => {
                if let [flags] = req.payload {
                    self.honor_offers = flags & pm::HONOR_OFFERS != 0;
                    say!("memd: policy honor-offers={}", u8::from(self.honor_offers));
                    self.reply(rq, txid, pm::status::OK, &[]);
                } else {
                    self.reply(rq, txid, pm::status::BAD_REQUEST, &[]);
                }
            }
            pm::OP_SCOPE => self.open_scope(rq, txid, req.payload, hs),
            pm::OP_PAGER => match word(req.payload) {
                Some(pages) => {
                    let Class::Client(scope) = class else { return };
                    let old = self.core.conn(key).and_then(|c| c.pager);
                    // (a pager is a registered client, so there are at most as many as clients; its entry asks the heap)
                    if old.is_none()
                        && !svc::tree_ask(&mut service::HeapRoom, 8, self.book.pagers_len())
                    {
                        return self.reply(rq, txid, pm::status::NO_ROOM, &[]);
                    }
                    if let Some(c) = self.core.conn_mut(key) {
                        c.pager = Some(pages);
                    }
                    if self.book.pager_set(scope, key, old, pages).is_err() {
                        if let Some(c) = self.core.conn_mut(key) {
                            c.pager = old;
                        }
                        return self.reply(rq, txid, pm::status::NO_ROOM, &[]);
                    }
                    self.reply(rq, txid, pm::status::OK, &[]);
                    // a pager that registers while the level is bad is asked at once
                    let level = self.level();
                    if level != Level::Normal {
                        if let Ok(n) = pm::encode_notice(level) {
                            let _ = self.core.send(key, n, None);
                            if let Some(c) = self.core.conn_mut(key) {
                                c.noticed = true;
                            }
                            self.book.note_trim(Some(scope));
                        }
                    }
                }
                None => self.reply(rq, txid, pm::status::BAD_REQUEST, &[]),
            },
            pm::OP_REPORT => match word(req.payload) {
                Some(pages) => {
                    let Some(c) = self.core.conn_mut(key) else {
                        return;
                    };
                    let Some(old) = c.pager else {
                        return self.reply(rq, txid, pm::status::DENIED, &[]);
                    };
                    c.pager = Some(pages);
                    let answered = core::mem::take(&mut c.noticed);
                    let class = c.class;
                    if let Class::Client(s) = class {
                        if self.book.pager_set(s, key, Some(old), pages).is_err() {
                            // (a refusal leaves the book as it was: so does the connection)
                            if let Some(c) = self.core.conn_mut(key) {
                                c.pager = Some(old);
                                c.noticed = answered;
                            }
                            return self.reply(rq, txid, pm::status::NO_ROOM, &[]);
                        }
                    }
                    if answered && pages < old {
                        self.book.note_released(
                            match class {
                                Class::Client(s) => Some(s),
                                _ => None,
                            },
                            old - pages,
                        );
                        say!("memd: pager={key} released={} held={pages}", old - pages);
                    }
                    self.reply(rq, txid, pm::status::OK, &[]);
                }
                None => self.reply(rq, txid, pm::status::BAD_REQUEST, &[]),
            },
            _ => {
                let scope = match class {
                    Class::Client(scope) => Some(scope),
                    Class::Control => None,
                    _ => return,
                };
                let s = self.stat_for(scope).to_bytes();
                self.reply(rq, txid, pm::status::OK, &s);
            }
        }
    }

    fn closed(&mut self, conn: Conn) {
        if let Some(a) = conn.account {
            let _ = self.core.accounts().close(a);
        }
        match conn.class {
            Class::Listener(s) => {
                self.book.listener_closed(s);
                self.drop_scope_if_done(s);
            }
            Class::Client(s) => {
                // (a pager goes from the set and from the figures; its key is found, not searched for)
                if let Some(pages) = conn.pager {
                    self.book.pager_gone(s, conn.key, pages);
                }
                self.book.client_removed(s);
                self.drop_scope_if_done(s);
            }
            _ => {}
        }
    }

    fn other_event(&mut self, key: u64, _observed: u32) {
        if key == PRESSURE_KEY {
            self.evaluate();
        }
    }

    fn next_deadline(&mut self) -> Option<u64> {
        // (nothing is due at NORMAL, and no job is read to say when: only whether a victim may exist)
        if self.bound == Level::Normal {
            return None;
        }
        self.reactor
            .next_wake(sys::clock_get(), self.book.marks() != 0)
    }

    fn tick(&mut self) {
        // (the level's changes arrive as events, and the requests that can change what is due evaluate themselves: this is only for a timer that
        // fell due, which at NORMAL there is none of, so a message served at NORMAL costs nothing here)
        if self.bound == Level::Normal {
            return;
        }
        // (`evaluate` may kill a job: the last request's client has its answer first)
        self.core.flush();
        self.evaluate();
    }
}

impl Memd {
    fn open_scope(&mut self, rq: Req, txid: u32, payload: &[u8], hs: &[u64]) {
        let offered = match payload {
            [0] if hs.len() == 2 => false,
            [1] if hs.len() == 3 => true,
            _ => {
                for &h in hs {
                    sys::handle_close(h);
                }
                return self.reply(rq, txid, pm::status::BAD_REQUEST, &[]);
            }
        };
        let listener = hs[0];
        // (the scope's room first: its record, and its account, which `open_account` asks the heap for)
        let account = if service::HeapRoom.room(SCOPE_BYTES)
            && svc::tree_ask(
                &mut service::HeapRoom,
                pm::Book::SCOPE_ENTRY,
                self.book.scopes_len(),
            ) {
            self.core.open_account(svc::ROOT, Limits::NONE).ok()
        } else {
            None
        };
        let Some(account) = account else {
            for &h in hs {
                sys::handle_close(h);
            }
            return self.reply(rq, txid, pm::status::NO_ROOM, &[]);
        };
        let Some(job) = Self::narrow_job(hs[1], Rights::INSPECT.0) else {
            sys::handle_close(listener);
            if offered {
                sys::handle_close(hs[2]);
            }
            let _ = self.core.accounts().close(account);
            return self.reply(rq, txid, pm::status::BAD_HANDLE, &[]);
        };
        let id = self.book.next_scope_id();
        let conn = Conn {
            class: Class::Listener(id),
            key: 0,
            account: None,
            pager: None,
            noticed: false,
        };
        // (the listener is a connection of the scope's account, which then lives as long as the listener or a client of it)
        let listener_key = match self.core.add_conn(listener, account, conn) {
            Some(k) => {
                if let Some(c) = self.core.conn_mut(k) {
                    c.key = k;
                }
                k
            }
            None => {
                sys::handle_close(listener);
                sys::handle_close(job);
                if offered {
                    sys::handle_close(hs[2]);
                }
                let _ = self.core.accounts().close(account);
                return self.reply(rq, txid, pm::status::BAD_HANDLE, &[]);
            }
        };
        let Ok(opened) = self.book.open_scope(job, account.0) else {
            // (the probes above said there was room: the heap changed since; the listener's connection and its account go)
            sys::handle_close(job);
            if offered {
                sys::handle_close(hs[2]);
            }
            self.core.close_conn(listener_key);
            return self.reply(rq, txid, pm::status::NO_ROOM, &[]);
        };
        debug_assert_eq!(opened, id);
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
        self.reply(rq, txid, pm::status::OK, &[marked]);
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
        core: Core::new(p.a1 as u64, POOL, 256, 3, 30_000, rt::service::Frame::Memd),
        pressure: pressure.a1 as u64,
        bound: Level::Normal,
        reactor: Reactor::new(),
        book: pm::Book::new(),
        honor_offers: false,
    };
    for (role, class) in [
        (Role::MemdControl, Class::Control),
        (Role::MemdAttach, Class::Attach),
    ] {
        if let Some(ch) = env.handle(role) {
            let conn = Conn {
                class,
                key: 0,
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
