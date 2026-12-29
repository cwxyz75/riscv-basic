//! `pidd`, the process server (SGN6): one per machine, started by init before any session. It gives every process the PID that means the same
//! everywhere, keeps its parent, group, session, scope and signal sets (the pure crate `pidtable`), and **knows each caller by the connection it
//! was given**: the port key of a request's connection says who asks, and no message carries a PID as proof. The protocol is `proto::pid`.
//!
//! **A process is registered in two steps** (the same for `fork`, `posix_spawn` and the shell). `RESERVE` on the parent's connection gives a PID, a
//! connection that is the child's and a one-use bind token; whoever makes the process sends `BIND` with the token and the process handle before
//! `process_start`. A reservation whose token is closed unused goes, so a program a launcher holds the request for keeps its PID when its asker
//! dies (an orphan). The channels are made by the client and passed in: the kernel objects are the client's to pay for.
//!
//! **Connections.** A process's (`Process`, the root one is init's, PID 1); a binder's (`BIND` and nothing else: a launcher's); a viewer's (look
//! only, with the view of one scope: `procd`'s). Only a process of the root scope (the system's own services) makes a binder or a viewer.
//!
//! **When a process ends** its entry's children go to the starter of its session's leader, a slice a turn of the loop, and it stays until its parent
//! says `REAP` (`pidtable`). An entry that goes takes its connection with it, so that no connection ever speaks for a PID that has gone.
//!
//! Handles: `ServicePid` (init's connection). It never waits for a client, and a refused allocation is `NO_MEMORY` to the caller.
#![no_std]
#![no_main]

use falloc::{FMap, FSet, FVec, OrAbort, Reserved};
use pidtable::{flags, Disposition, Error, Pid, ScopeId, State, Table, INIT, ROOT_SCOPE};
use proto::pid::{self, disposition, op, status, Reply, Request};
use proto::startup::Role;
use rt::abi::info::kind;
use rt::abi::rights::{ProcessRights, Rights};
use rt::abi::signals;
use rt::service::{self, Core, Req, Service};
use rt::startup::{self, EXIT_BAD_STARTUP, EXIT_NO_STARTUP};
use rt::sys;
use svc::Limits;

const POOL: Limits = Limits::NONE;
/// Port keys: a process handle bound for TERMINATED, or a bind token's end bound for PEER_CLOSED, each with the PID in the low bits.
const PROC_KEY: u64 = 1 << 63;
const TOKEN_KEY: u64 = 1 << 63 | 1 << 62;
/// The orphans moved in one turn of the loop.
const ORPHANS_A_TURN: usize = 256;
const HOLD_TIMEOUT: u64 = 30_000;

#[derive(Clone, Copy)]
enum Conn {
    Process(Pid),
    Binder,
    Viewer(ScopeId),
}

/// What the server keeps of an entry beside what `pidtable` does.
#[derive(Default)]
struct Data {
    /// The process (0 while reserved, and for init).
    proc: u64,
    koid: u64,
    /// The key of its connection (0 once that has closed).
    conn: u64,
    /// Our end of the channel whose other end is the bind token (0 once used), and the token's koid.
    token: u64,
    token_koid: u64,
    /// The koid of our end.
    token_end: u64,
    /// The VMO of its strings (0: none).
    strings: u64,
    argc: u32,
    envc: u32,
    len: u32,
}

struct Pidd {
    core: Core<Conn>,
    table: Table<Data>,
    /// The bind tokens in use, by the koid of the end the client holds.
    tokens: FMap<u64, Pid>,
    /// Our ends of those channels, by koid. Together with the ends of the connections they are the channel ends held here: **no channel has
    /// both its ends among them**, for it would never say `PEER_CLOSED`, and what hangs on that (a reservation, a connection) would stay.
    ends: FSet<u64>,
    /// The processes bound, by koid: no process has two entries.
    procs: FMap<u64, Pid>,
}

/// What an entry that is gone held: closed, unbound and out of the maps, and its connection ended (`released` of `pidtable`).
struct Gone<'a> {
    core: &'a mut Core<Conn>,
    tokens: &'a mut FMap<u64, Pid>,
    ends: &'a mut FSet<u64>,
    procs: &'a mut FMap<u64, Pid>,
}

impl Gone<'_> {
    fn drop_entry(&mut self, pid: Pid, d: Data) {
        let port = self.core.port();
        if d.token != 0 {
            sys::port_unbind(port, TOKEN_KEY | u64::from(pid));
            sys::handle_close(d.token);
            self.tokens.remove(&d.token_koid);
            self.ends.remove(&d.token_end);
        }
        if d.proc != 0 {
            sys::port_unbind(port, PROC_KEY | u64::from(pid));
            sys::handle_close(d.proc);
            self.procs.remove(&d.koid);
        }
        if d.strings != 0 {
            sys::handle_close(d.strings);
        }
        if d.conn != 0 {
            self.core.close_conn(d.conn);
        }
    }
}

/// Run `f` on the table, releasing what the entries it lets go held.
fn with_table<R>(
    s: &mut Pidd,
    f: impl FnOnce(&mut Table<Data>, &mut dyn FnMut(Pid, Data)) -> R,
) -> R {
    let mut gone = Gone {
        core: &mut s.core,
        tokens: &mut s.tokens,
        ends: &mut s.ends,
        procs: &mut s.procs,
    };
    f(&mut s.table, &mut |pid, d| gone.drop_entry(pid, d))
}

fn close_all(hs: &[u64]) {
    for &h in hs {
        sys::handle_close(h);
    }
}

fn status_of(e: Error) -> i32 {
    match e {
        Error::NoMemory => status::NO_MEMORY,
        Error::NoProcess => status::NO_PROCESS,
        Error::TooDeep => status::TOO_DEEP,
        Error::Full => status::FULL,
        Error::BadArgument => status::BAD_REQUEST,
    }
}

/// Whether `vmo` holds `len` bytes that no client's pager stands behind.
fn plain_memory(vmo: u64, len: u64) -> bool {
    use rt::abi::info::vmo_info_flags as f;
    sys::vmo_record(vmo).is_ok_and(|i| {
        i.flags & (f::PAGER | f::CHILD | f::PHYSICAL | f::DMA) == 0
            && len <= i.size
            && len <= proto::startup::BLOCK_MAX as u64
    })
}

/// How many handles a request carries.
fn handles_of(r: &Request) -> Option<usize> {
    match r.op {
        op::RESERVE => Some(2),
        op::BIND => Some(if r.x[0] > 0 { 3 } else { 2 }),
        op::BINDER | op::VIEWER => Some(1),
        op::HELLO
        | op::SETS
        | op::SIGNAL
        | op::REAP
        | op::PAGE
        | op::SUMMARY
        | op::INFO
        | op::SCOPE => Some(0),
        _ => None,
    }
}

/// An answer: the four words and, for the others, the handles and payload.
#[derive(Default)]
struct Answer {
    a: u32,
    b: u32,
    x: [u32; 4],
}

impl Pidd {
    fn reply(&mut self, rq: Req, txid: u32, st: i32, ans: Answer) {
        let r = Reply {
            txid,
            status: st,
            a: ans.a,
            b: ans.b,
            x: ans.x,
        };
        let _ = self.core.reply_copy(rq, &r.to_bytes(), None);
    }

    /// A reply with handles or a payload. A heap that cannot hold it answers NO_MEMORY and closes the handles.
    fn reply_with(&mut self, rq: Req, txid: u32, ans: Answer, payload: &[u8], hs: &[u64]) {
        let r = Reply {
            txid,
            status: status::OK,
            a: ans.a,
            b: ans.b,
            x: ans.x,
        };
        let mut bytes = FVec::new();
        let mut handles = FVec::new();
        if bytes.try_extend_from_slice(&r.to_bytes()).is_err()
            || bytes.try_extend_from_slice(payload).is_err()
            || handles.try_extend_from_slice(hs).is_err()
        {
            close_all(hs);
            return self.reply(rq, txid, status::NO_MEMORY, Answer::default());
        }
        let _ = self.core.reply_handles(rq, bytes, handles);
    }

    /// The scope whose view the connection has, and the process it is (`None`: it is no process).
    fn view(&self, conn: Conn) -> Option<(ScopeId, Option<Pid>)> {
        match conn {
            Conn::Process(p) => {
                let i = self.table.info(p)?;
                (!matches!(i.state, State::Exited(_))).then_some((i.scope, Some(p)))
            }
            Conn::Viewer(s) => Some((s, None)),
            Conn::Binder => None,
        }
    }

    /// The channel end `ch`, which is to be held: its koid and its peer's, unless its peer is held here already.
    fn free_end(&self, ch: u64) -> Option<(u64, u64)> {
        let ids = sys::koids(ch);
        let (own, peer) = (ids.a1 as u64, ids.a2 as u64);
        (ids.status == 0 && !self.core.serves(peer) && !self.ends.contains(&peer))
            .then_some((own, peer))
    }

    /// `RESERVE`: a child of `parent`. The handles are consumed.
    fn reserve(&mut self, parent: Pid, fl: u16, conn: u64, token: u64) -> Result<Pid, i32> {
        let fail = |e: i32| {
            close_all(&[conn, token]);
            Err(e)
        };
        // (neither end's peer may be held here, the other one's included)
        let (Some((conn_end, conn_peer)), Some((token_end, token_koid))) =
            (self.free_end(conn), self.free_end(token))
        else {
            return fail(status::BAD_REQUEST);
        };
        if conn_peer == token_end
            || token_koid == conn_end
            || token_koid == 0
            || self.tokens.contains_key(&token_koid)
        {
            return fail(status::BAD_REQUEST);
        }
        if self.tokens.reserve(1).is_err() || self.ends.try_insert(token_end).is_err() {
            return fail(status::NO_MEMORY);
        }
        // (a forked child shows its parent's strings)
        let mut data = Data::default();
        if fl & flags::FORK != 0 {
            if let Some(p) = self.table.data(parent).filter(|p| p.strings != 0) {
                let d = sys::handle_duplicate(p.strings, Rights::SAME.0);
                if d.status != 0 {
                    self.ends.remove(&token_end);
                    return fail(status::NO_MEMORY);
                }
                (data.strings, data.argc, data.envc, data.len) =
                    (d.a1 as u64, p.argc, p.envc, p.len);
            }
        }
        let strings = data.strings;
        let pid = match self.table.reserve(parent, fl, data) {
            Ok(p) => p,
            Err(e) => {
                self.ends.remove(&token_end);
                if strings != 0 {
                    sys::handle_close(strings);
                }
                return fail(status_of(e));
            }
        };
        let Ok(key) = self.core.try_add_conn(conn, svc::ROOT, Conn::Process(pid)) else {
            self.ends.remove(&token_end);
            with_table(self, |t, gone| t.cancel(pid, gone));
            return fail(status::NO_MEMORY);
        };
        if let Some(d) = self.table.data_mut(pid) {
            d.conn = key;
        }
        let b = sys::port_bind(
            self.core.port(),
            token,
            signals::PEER_CLOSED,
            TOKEN_KEY | u64::from(pid),
        );
        if b.status != 0 {
            sys::handle_close(token);
            self.ends.remove(&token_end);
            with_table(self, |t, gone| t.cancel(pid, gone));
            return Err(status::NO_MEMORY);
        }
        if let Some(d) = self.table.data_mut(pid) {
            (d.token, d.token_koid, d.token_end) = (token, token_koid, token_end);
        }
        self.tokens
            .insert_reserved(token_koid, pid)
            .map(drop)
            .reserved();
        Ok(pid)
    }

    /// `BIND`: the handles (`token`, `proc`, the strings if any) are consumed.
    fn bind(&mut self, r: &Request, hs: &[u64]) -> Result<Pid, i32> {
        let (token, proc) = (hs[0], hs[1]);
        let strings = hs.get(2).copied().unwrap_or(0);
        let fail = |e: i32| {
            close_all(hs);
            Err(e)
        };
        let ids = sys::koids(token);
        let found = (ids.status == 0)
            .then(|| self.tokens.get(&(ids.a1 as u64)).copied())
            .flatten();
        let Some(pid) = found else {
            return fail(status::DENIED);
        };
        // (a process handle that may end it: a handle that only looks cannot say which process a PID is; and one that can be waited on,
        // looked at and passed on, which is what is done with it)
        let needed = u64::from(
            Rights::WAIT.0
                | Rights::INSPECT.0
                | Rights::DUPLICATE.0
                | Rights::TRANSFER.0
                | ProcessRights::KILL.bits(),
        );
        let Ok(basic) = sys::handle_basic(proc) else {
            return fail(status::DENIED);
        };
        if basic.kind != kind::PROCESS
            || basic.rights & needed != needed
            || self.procs.contains_key(&basic.koid)
        {
            return fail(status::DENIED);
        }
        let Ok(len) = u32::try_from(r.x[0]) else {
            return fail(status::BAD_REQUEST);
        };
        // (`/proc` reads the strings: a VMO whose pages a pager supplies could hold its reader for ever)
        // (and it is duplicated for each viewer)
        let readable = u64::from(Rights::READ.0 | Rights::DUPLICATE.0);
        if strings != 0
            && !(sys::handle_basic(strings).is_ok_and(|b| b.rights & readable == readable)
                && plain_memory(strings, r.x[0]))
        {
            return fail(status::DENIED);
        }
        if self.procs.reserve(1).is_err() {
            return fail(status::NO_MEMORY);
        }
        let w = sys::port_bind(
            self.core.port(),
            proc,
            signals::TERMINATED,
            PROC_KEY | u64::from(pid),
        );
        if w.status != 0 {
            use rt::abi::status::Status;
            let short = w.status == Status::NoMemory.code() || w.status == Status::Quota.code();
            return fail(if short {
                status::NO_MEMORY
            } else {
                status::DENIED
            });
        }
        if self.table.bind(pid).is_err() {
            sys::port_unbind(self.core.port(), PROC_KEY | u64::from(pid));
            return fail(status::DENIED);
        }
        self.procs
            .insert_reserved(basic.koid, pid)
            .map(drop)
            .reserved();
        sys::handle_close(token);
        let port = self.core.port();
        // (the binding of our end of the token goes before that end does)
        if let Some(d) = self.table.data_mut(pid) {
            (d.proc, d.koid) = (proc, basic.koid);
            if strings != 0 {
                if d.strings != 0 {
                    sys::handle_close(d.strings);
                }
                (d.strings, d.argc, d.envc, d.len) = (strings, r.a, r.b, len);
            }
            sys::port_unbind(port, TOKEN_KEY | u64::from(pid));
            sys::handle_close(d.token);
            self.tokens.remove(&d.token_koid);
            self.ends.remove(&d.token_end);
            d.token = 0;
        }
        Ok(pid)
    }

    /// `BINDER` and `VIEWER`: a connection for a system service.
    fn connection(&mut self, from: Pid, conn: Conn, ch: u64) -> Result<(), i32> {
        // (`VIEWER` hands out handles on processes: the system's own services alone ask for one)
        if self.table.info(from).map(|i| i.scope) != Some(ROOT_SCOPE) {
            sys::handle_close(ch);
            return Err(status::DENIED);
        }
        if self.free_end(ch).is_none() || self.core.try_add_conn(ch, svc::ROOT, conn).is_err() {
            sys::handle_close(ch);
            return Err(status::NO_MEMORY);
        }
        Ok(())
    }

    /// `PAGE`, `SUMMARY`, `INFO` and `SCOPE`, for a view (the connection's, or that of a scope nested in it).
    fn look(&mut self, rq: Req, r: &Request, view: ScopeId, viewer: bool) {
        let view = match r.x[0] {
            0 => view,
            s if self.table.scope_in_view(view, s) => s,
            // (a scope that is gone or not nested in the connection's shows nothing)
            _ => return self.reply(rq, r.txid, status::NO_PROCESS, Answer::default()),
        };
        match r.op {
            op::PAGE => {
                let mut out = [0u8; 4 * pid::PAGE_PIDS];
                let mut n = 0;
                let next = self
                    .table
                    .page(view, r.b, pid::PAGE_PIDS, &mut |p| {
                        out[4 * n..4 * n + 4].copy_from_slice(&p.to_le_bytes());
                        n += 1;
                    })
                    .unwrap_or(0);
                let ans = Answer {
                    a: n as u32,
                    b: 0,
                    x: [next, 0, 0, 0],
                };
                self.reply_with(rq, r.txid, ans, &out[..4 * n], &[]);
            }
            op::SUMMARY => {
                let (running, known, last) = self.table.summary(view);
                let ans = Answer {
                    a: running,
                    b: known,
                    x: [last, 0, 0, 0],
                };
                self.reply(rq, r.txid, status::OK, ans);
            }
            op::SCOPE => {
                let scope = self
                    .table
                    .info(r.b)
                    .filter(|i| i.state != State::Reserved && self.table.in_view(view, r.b))
                    .map(|i| i.scope);
                match scope {
                    Some(s) => {
                        let ans = Answer {
                            a: 0,
                            b: 0,
                            x: [s as u32, (s >> 32) as u32, 0, 0],
                        };
                        self.reply(rq, r.txid, status::OK, ans);
                    }
                    None => self.reply(rq, r.txid, status::NO_PROCESS, Answer::default()),
                }
            }
            _ => self.info(rq, r, view, viewer),
        }
    }

    fn info(&mut self, rq: Req, r: &Request, view: ScopeId, viewer: bool) {
        let info = (self.table.in_view(view, r.b))
            .then(|| self.table.info(r.b))
            .flatten()
            .filter(|i| i.state != State::Reserved);
        let (Some(i), Some(d)) = (info, self.table.data(r.b)) else {
            return self.reply(rq, r.txid, status::NO_PROCESS, Answer::default());
        };
        let (state, code) = match i.state {
            State::Exited(c) => (pid::state::EXITED, c as u32),
            _ => (pid::state::RUNNING, 0),
        };
        // (a parent the view does not see has no number in it)
        let ppid = if self.table.in_view(view, i.ppid) {
            i.ppid
        } else {
            0
        };
        let mut ans = Answer {
            a: state,
            b: code,
            x: [ppid, d.argc, d.envc, 0],
        };
        // (handles go to a viewer alone: what it shows of them is `/proc`)
        let (mut hs, mut n) = ([0u64; 2], 0);
        if viewer && d.proc != 0 {
            let p = sys::handle_duplicate(
                d.proc,
                Rights::INSPECT.0 | Rights::WAIT.0 | Rights::TRANSFER.0,
            );
            if p.status != 0 {
                return self.reply(rq, r.txid, status::NO_MEMORY, Answer::default());
            }
            (hs[0], n) = (p.a1 as u64, 1);
            if d.strings != 0 {
                let s = sys::handle_duplicate(d.strings, Rights::READ.0 | Rights::TRANSFER.0);
                if s.status != 0 {
                    close_all(&hs[..n]);
                    return self.reply(rq, r.txid, status::NO_MEMORY, Answer::default());
                }
                (hs[1], n) = (s.a1 as u64, 2);
                ans.x[3] = d.len;
            }
        }
        self.reply_with(rq, r.txid, ans, &[], &hs[..n]);
    }

    fn serve(&mut self, rq: Req, r: Request, conn: Conn, hs: &[u64]) {
        let txid = r.txid;
        let denied = |s: &mut Pidd| {
            close_all(hs);
            s.reply(rq, txid, status::DENIED, Answer::default());
        };
        let done = |s: &mut Pidd, res: Result<(), i32>| {
            s.reply(rq, txid, res.err().unwrap_or(status::OK), Answer::default());
        };
        if let Conn::Binder = conn {
            if r.op != op::BIND {
                return denied(self);
            }
        }
        if r.op == op::BIND {
            if let Conn::Viewer(_) = conn {
                return denied(self);
            }
            let res = self.bind(&r, hs);
            let (st, a) = match res {
                Ok(p) => (status::OK, p),
                Err(e) => (e, 0),
            };
            return self.reply(
                rq,
                txid,
                st,
                Answer {
                    a,
                    ..Answer::default()
                },
            );
        }
        let Some((scope, me)) = self.view(conn) else {
            return denied(self);
        };
        if matches!(r.op, op::PAGE | op::SUMMARY | op::INFO | op::SCOPE) {
            return self.look(rq, &r, scope, me.is_none());
        }
        let Some(me) = me else {
            return denied(self);
        };
        match r.op {
            op::RESERVE => {
                let res = self.reserve(me, r.flags, hs[0], hs[1]);
                let (st, a) = match res {
                    Ok(p) => (status::OK, p),
                    Err(e) => (e, 0),
                };
                self.reply(
                    rq,
                    txid,
                    st,
                    Answer {
                        a,
                        ..Answer::default()
                    },
                );
            }
            op::HELLO => {
                if r.flags & pid::hello::SETS != 0 {
                    if let Err(e) = self.table.set_sets(me, r.x[0], r.x[1], r.x[2]) {
                        return done(self, Err(status_of(e)));
                    }
                }
                let ans = self
                    .table
                    .info(me)
                    .map_or_else(Answer::default, |i| Answer {
                        a: i.pid,
                        b: if self.table.in_view(scope, i.ppid) {
                            i.ppid
                        } else {
                            0
                        },
                        x: [i.pgid, i.sid, u32::from(i.depth), 0],
                    });
                self.reply(rq, txid, status::OK, ans);
            }
            op::SETS => {
                let res = self.table.set_sets(me, r.x[0], r.x[1], r.x[2]);
                done(self, res.map_err(status_of));
            }
            op::SIGNAL => {
                let (st, a) = match self.table.signal(me, r.a, r.b) {
                    Ok(d) => (
                        status::OK,
                        match d {
                            Disposition::Exists => disposition::EXISTS,
                            Disposition::Ignored => disposition::IGNORED,
                            Disposition::Kept => disposition::KEPT,
                            Disposition::Default => disposition::DEFAULT,
                        },
                    ),
                    Err(e) => (status_of(e), 0),
                };
                self.reply(
                    rq,
                    txid,
                    st,
                    Answer {
                        a,
                        ..Answer::default()
                    },
                );
            }
            op::REAP => {
                with_table(self, |t, gone| t.reap(me, r.a, gone));
                // (written, not called: nothing to answer)
                if rq.rid != 0 {
                    done(self, Ok(()));
                }
            }
            op::BINDER => {
                let res = self.connection(me, Conn::Binder, hs[0]);
                done(self, res);
            }
            op::VIEWER => {
                let res = match self
                    .table
                    .info(r.a)
                    .filter(|_| self.table.in_view(scope, r.a))
                {
                    Some(i) => self.connection(me, Conn::Viewer(i.scope), hs[0]),
                    None => {
                        close_all(hs);
                        Err(status::NO_PROCESS)
                    }
                };
                done(self, res);
            }
            _ => denied(self),
        }
    }

    /// The process `pid` ended.
    fn ended(&mut self, pid: Pid) {
        let Some(proc) = self.table.data(pid).map(|d| d.proc).filter(|&p| p != 0) else {
            return;
        };
        let code = sys::process_exit_code(proc);
        if code.status != 0 {
            return;
        }
        sys::port_unbind(self.core.port(), PROC_KEY | u64::from(pid));
        with_table(self, |t, gone| t.exit(pid, code.a1 as i64 as i32, gone));
    }
}

impl Service for Pidd {
    type Conn = Conn;

    fn core(&mut self) -> &mut Core<Conn> {
        &mut self.core
    }

    fn request(&mut self, rq: Req, msg: &[u8], hs: &[u64]) {
        let Some(r) = Request::decode(msg) else {
            close_all(hs);
            return self.core.close_conn(rq.key);
        };
        let Some(&conn) = self.core.conn(rq.key) else {
            return close_all(hs);
        };
        if handles_of(&r) != Some(hs.len()) {
            close_all(hs);
            return self.reply(rq, r.txid, status::BAD_REQUEST, Answer::default());
        }
        self.serve(rq, r, conn, hs);
    }

    /// The connection of a process that has ended (or whose holder closed it): the entry stays.
    fn closed(&mut self, _conn: Conn) {}

    fn other_event(&mut self, key: u64, observed: u32) {
        let pid = key as u32;
        if key & TOKEN_KEY == TOKEN_KEY {
            if observed & signals::PEER_CLOSED != 0 {
                // (the token is closed unused: the reservation goes)
                with_table(self, |t, gone| t.cancel(pid, gone));
            }
        } else if key & PROC_KEY == PROC_KEY && observed & signals::TERMINATED != 0 {
            self.ended(pid);
        }
    }

    fn next_deadline(&mut self) -> Option<u64> {
        self.table.busy().then_some(0)
    }

    fn tick(&mut self) {
        if self.table.busy() {
            with_table(self, |t, gone| t.step(ORPHANS_A_TURN, gone));
        }
    }
}

#[no_mangle]
pub fn app_main() -> i32 {
    let env = match startup::read() {
        Ok(e) => e,
        Err(startup::EnvError::NoMessage) => return EXIT_NO_STARTUP,
        Err(_) => return EXIT_BAD_STARTUP,
    };
    let Some(root) = env.handle(Role::ServicePid) else {
        return 3;
    };
    let p = sys::port_create();
    if p.status != 0 {
        return 4;
    }
    let mut d = Pidd {
        core: Core::new(
            p.a1 as u64,
            POOL,
            pid::REQUEST_BYTES,
            pid::MAX_HANDLES,
            HOLD_TIMEOUT,
            rt::service::Frame::Short,
        ),
        table: Table::new(Data::default())
            .map_err(|_| falloc::NoMemory)
            .or_abort("the process table"),
        tokens: FMap::new(),
        ends: FSet::new(),
        procs: FMap::new(),
    };
    let Some(key) = d.core.add_conn(root, svc::ROOT, Conn::Process(INIT)) else {
        return 5;
    };
    if let Some(data) = d.table.data_mut(INIT) {
        data.conn = key;
    }
    service::run(&mut d)
}
