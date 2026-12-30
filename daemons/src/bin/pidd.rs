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
//! **Signals** (SGN7). The server applies each signal's default, and `SIGKILL`, `SIGSTOP` and `SIGCONT`, with the process handle; a caught or
//! blocked one is written to the process's connection and stays pending until it says `ACK`. A child's end, stop and going on are written to its
//! parent's. What is owed is bits in the table, written as there is room: a client that does not read holds up nothing and grows nothing.
//! A signal to a group or to everyone goes to at most [`MEMBERS_A_TURN`] members a turn of the loop, other requests served between.
//!
//! Handles: `ServicePid` (init's connection). It never waits for a client, and a refused allocation is `NO_MEMORY` to the caller.
#![no_std]
#![no_main]

use falloc::{FDeque, FMap, FSet, FVec, OrAbort, Reserved};
use pidtable::{
    flags, Act, Child, ChildState, Disposition, Error, Key, Message, Pid, Record, ScopeId, Sent,
    State, Table, Target, Tcset, TermId, INIT, ROOT_SCOPE, SI_QUEUE, SI_USER,
};
use proto::pid::{self, child, disposition, op, push, status, Reply, Request};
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
/// The process's STOPPED and RESUMED; the room of a connection that was full; a ticket's end (the low bits its number).
const STOP_KEY: u64 = 1 << 63 | 1 << 61;
const ROOM_KEY: u64 = 1 << 63 | 1 << 60;
const TICKET_KEY: u64 = 1 << 63 | 1 << 59;
/// A terminal's channel (the low bits its number).
const TTY_KEY: u64 = 1 << 63 | 1 << 62 | 1 << 61;
/// The end a listener keeps (the low bits its number).
const LISTEN_KEY: u64 = 1 << 63 | 1 << 60 | 1 << 59;
const KIND: u64 = 0x1f << 59;
/// The members of a group or a scope signalled in one turn of the loop, and the messages written in one.
const MEMBERS_A_TURN: usize = 256;
const WRITES_A_TURN: usize = 256;
/// The orphans moved in one turn of the loop.
const ORPHANS_A_TURN: usize = 256;
const HOLD_TIMEOUT: u64 = 30_000;

/// The bytes of a record as it is queued in a stash: its number, `si_code` and the value.
const STASHED_BYTES: usize = 24;

/// The queue of one sender's signals for one target (SGN8): a channel **the sender made**, both ends held here, so that each record
/// queued in it is memory of the sender's job (the kernel charges a queued message to the receiving end's job) and the server holds
/// none. Nothing waits on it, so that both its ends are here holds up nothing (SV2). What the sender does to it through a duplicate of
/// an end it kept changes its own signals only.
struct Chan {
    /// Where records are written, and where they queue.
    tx: u64,
    rx: u64,
    /// The ends' koids, for [`Table::holds_end`].
    koids: [u64; 2],
}

impl pidtable::Stash for Chan {
    fn push(&mut self, r: Record) -> bool {
        let mut b = [0u8; STASHED_BYTES];
        b[0..8].copy_from_slice(&r.seq.to_le_bytes());
        b[8..12].copy_from_slice(&r.code.to_le_bytes());
        b[16..24].copy_from_slice(&r.value.to_le_bytes());
        sys::channel_write(self.tx, b.as_ptr(), b.len(), core::ptr::null(), 0).status == 0
    }

    fn read(&self, max: u32, f: &mut dyn FnMut(Record)) {
        let mut from = 0;
        for _ in 0..max {
            let mut b = [0u8; STASHED_BYTES];
            let r = sys::channel_peek_dup_from(
                self.rx,
                b.as_mut_ptr(),
                b.len(),
                core::ptr::null_mut(),
                0,
                from,
            );
            if r.status != 0 || r.a1 != b.len() {
                return;
            }
            from = (r.a2 as u64 >> rt::abi::channel_read_flags::SERIAL_SHIFT) + 1;
            let word = |at: usize| u64::from_le_bytes(core::array::from_fn(|i| b[at + i]));
            // (only the two codes a sender may give: a forged one is SI_QUEUE)
            let code = if word(8) as u32 as i32 == SI_USER {
                SI_USER
            } else {
                SI_QUEUE
            };
            f(Record {
                seq: word(0),
                code,
                value: word(16),
            });
        }
    }

    fn koids(&self) -> [u64; 2] {
        self.koids
    }

    fn pop(&mut self, n: u32) {
        let mut b = [0u8; STASHED_BYTES];
        for _ in 0..n {
            sys::channel_read(self.rx, b.as_mut_ptr(), b.len(), core::ptr::null_mut(), 0);
        }
    }
}

impl Drop for Chan {
    fn drop(&mut self) {
        sys::handle_close(self.tx);
        sys::handle_close(self.rx);
    }
}

type Processes = Table<Data, Chan>;

#[derive(Clone, Copy)]
enum Conn {
    Process(Pid),
    Binder,
    Viewer(ScopeId),
    /// The connection `EXEC_PREPARE` of the PID was given, the `n`th of all: it serves `HELLO` alone, and holds it.
    Exec(Pid, u64),
}

/// An `exec` between `EXEC_PREPARE` and its end.
struct Exec {
    /// The new program's connection, and the koid of our end of it.
    key: u64,
    end: u64,
    n: u64,
    /// The new program's `HELLO`, not yet answered.
    hello: Option<(Req, u32)>,
}

/// What the server keeps of an entry beside what `pidtable` does.
#[derive(Default)]
struct Data {
    /// The process (0 while reserved, and for init).
    proc: u64,
    koid: u64,
    /// The koid of the first process bound: the PID's name whatever `exec`s it makes.
    ident: u64,
    exec: Option<Exec>,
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
    /// The child of its last `RESERVE(FORK)`, and which entry of that number it is (0: none): until it is started, only this process
    /// can start it.
    forking: (Pid, u64),
}

struct Pidd {
    core: Core<Conn>,
    table: Processes,
    /// The bind tokens in use, by the koid of the end the client holds.
    tokens: FMap<u64, Pid>,
    /// Our ends of those channels, by koid. Together with the ends of the connections they are the channel ends held here: **no channel has
    /// both its ends among them**, for it would never say `PEER_CLOSED`, and what hangs on that (a reservation, a connection) would stay.
    ends: FSet<u64>,
    /// The processes bound, by koid (and by the PID's own, [`Data::ident`]): no process has two entries.
    procs: FMap<u64, Pid>,
    /// The `exec`s under way, by the koid of our end of their connection.
    execs: FMap<u64, Pid>,
    next_exec: u64,
    /// The old connection of an `exec` just committed: closed once the caller is answered.
    close_after: u64,
    /// The process an `exec` has replaced, to be ended once its caller is answered (0: none).
    kill_after: u64,
    /// The signals to a group or a scope that are not done: one for each call that waits (never more than its callers' threads).
    walks: FDeque<Walk>,
    /// The tickets not asked about, by the koid of the end the client holds, and that koid by the ticket's number.
    tickets: FMap<u64, Ticket>,
    ticket_numbers: FMap<u64, u64>,
    next_ticket: u64,
    /// Our end of each terminal's channel (`proto::pid::ttysig`), by the terminal, and its koid.
    terminals: FMap<TermId, Terminal>,
    /// Who listens, by the koid of the channel end listened on, and that koid by the record's number (from `next_ticket`'s).
    listeners: FMap<u64, Listener>,
    listener_numbers: FMap<u64, u64>,
}

struct Listener {
    /// Our end of the channel whose other end the listener keeps.
    end: u64,
    /// The koid of our end.
    end_koid: u64,
    number: u64,
    pid: Pid,
    serial: u64,
}

struct Walk {
    rq: Req,
    txid: u32,
    caller: Pid,
    target: Target,
    sig: u32,
    after: Pid,
    found: bool,
}

struct Ticket {
    /// Our end of the channel whose other end is the ticket.
    end: u64,
    /// The koid of our end.
    end_koid: u64,
    number: u64,
    pid: Pid,
    /// The entry that asked ([`Table::serial`]): a number given again is another process.
    serial: u64,
    /// The koid of the end it is to arrive at: asked about from anywhere else it names nobody.
    at: u64,
}

/// What an entry that is gone held: closed, unbound and out of the maps, and its connection ended (`released` of `pidtable`).
struct Gone<'a> {
    core: &'a mut Core<Conn>,
    tokens: &'a mut FMap<u64, Pid>,
    ends: &'a mut FSet<u64>,
    procs: &'a mut FMap<u64, Pid>,
    execs: &'a mut FMap<u64, Pid>,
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
        sys::port_unbind(port, ROOM_KEY | u64::from(pid));
        if d.proc != 0 {
            sys::port_unbind(port, STOP_KEY | u64::from(pid));
            sys::port_unbind(port, PROC_KEY | u64::from(pid));
            sys::handle_close(d.proc);
            self.procs.remove(&d.koid);
            self.procs.remove(&d.ident);
        }
        // (the new program's `HELLO` fails, and it ends)
        if let Some(x) = d.exec {
            self.execs.remove(&x.end);
            self.core.close_conn(x.key);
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
    f: impl FnOnce(&mut Processes, &mut dyn FnMut(Pid, Data)) -> R,
) -> R {
    let mut gone = Gone {
        core: &mut s.core,
        tokens: &mut s.tokens,
        ends: &mut s.ends,
        procs: &mut s.procs,
        execs: &mut s.execs,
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
        Error::Permission => status::PERMISSION,
        Error::Access => status::ACCESS,
        Error::NoTerminal => status::NO_TERMINAL,
        Error::Orphaned => status::ORPHANED,
    }
}

fn disposition_of(d: Disposition) -> u32 {
    match d {
        Disposition::Exists => disposition::EXISTS,
        Disposition::Ignored => disposition::IGNORED,
        Disposition::Kept => disposition::KEPT,
        Disposition::Default => disposition::DEFAULT,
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
        op::RESERVE | op::LISTEN => Some(2),
        op::BIND => Some(if r.x[0] > 0 { 3 } else { 2 }),
        op::BINDER | op::VIEWER | op::TICKET | op::WHO | op::TERMINAL | op::EXEC_PREPARE => Some(1),
        op::EXEC_COMMIT => Some(1 + usize::from(r.flags & pid::exec::STRINGS != 0)),
        op::QUEUE => Some(if r.flags & pid::queue::STASH != 0 {
            2
        } else {
            0
        }),
        op::SETPGID
        | op::SETSID
        | op::GETPG
        | op::ACK
        | op::RETURN
        | op::PIDFD
        | op::EXEC_ABORT
        | op::EXEC_WHO
        | op::FETCH
        | op::LISTENER
        | op::CHILDREN
        | op::ENDED
        | op::HELLO
        | op::SETS
        | op::SIGNAL
        | op::REAP
        | op::PAGE
        | op::SUMMARY
        | op::INFO
        | op::SCOPE
        | op::TCSETPGRP
        | op::TCGETPGRP
        | op::TTYPAGE
        | op::TTYCHECK
        | op::TTYSET => Some(0),
        _ => None,
    }
}

/// A terminal: the server's end of its channel, the koid of that end, and the page its session's processes read ([`pid::ttypage`]).
struct Terminal {
    ch: u64,
    end_koid: u64,
    page: u64,
    /// How often the foreground group has changed, and what the page says.
    gen: u32,
    shown: (Pid, bool),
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
            Conn::Binder | Conn::Exec(..) => None,
        }
    }

    /// The channel end `ch`, which is to be held: its koid and its peer's, unless its peer is held here already.
    fn free_end(&self, ch: u64) -> Option<(u64, u64)> {
        let ids = sys::koids(ch);
        let (own, peer) = (ids.a1 as u64, ids.a2 as u64);
        (ids.status == 0
            && !self.core.serves(peer)
            && !self.ends.contains(&peer)
            && !self.table.holds_end(peer))
        .then_some((own, peer))
    }

    /// `RESERVE`: a child of `parent`. The handles are consumed.
    fn reserve(
        &mut self,
        parent: Pid,
        fl: u16,
        chain: u64,
        conn: u64,
        token: u64,
    ) -> Result<Pid, i32> {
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
            || self.ends.contains(&token_end)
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
        let pid = match self.table.reserve_chain(parent, fl, chain, data) {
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
        if fl & flags::FORK != 0 {
            let serial = self.table.serial(pid);
            if let Some(d) = self.table.data_mut(parent) {
                d.forking = (pid, serial);
            }
        }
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
        let Some(basic) = self.bindable(proc) else {
            return fail(status::DENIED);
        };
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
        let stops = sys::port_bind_flags(
            self.core.port(),
            proc,
            signals::STOPPED | signals::RESUMED,
            STOP_KEY | u64::from(pid),
            rt::abi::port_flags::EDGE,
        );
        if stops.status != 0 {
            sys::port_unbind(self.core.port(), PROC_KEY | u64::from(pid));
            return fail(status::NO_MEMORY);
        }
        if self.table.bind(pid).is_err() {
            sys::port_unbind(self.core.port(), STOP_KEY | u64::from(pid));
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
            (d.proc, d.koid, d.ident) = (proc, basic.koid, basic.koid);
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
        // (what was sent to the reservation)
        self.held(pid);
        Ok(pid)
    }

    /// The facts of a process handle a PID may be given to: one that may end it (a handle that only looks cannot say which process a PID
    /// is), that can be waited on, looked at and passed on, and whose process has no entry.
    fn bindable(&self, proc: u64) -> Option<rt::abi::info::HandleBasic> {
        let needed = u64::from(
            Rights::WAIT.0
                | Rights::INSPECT.0
                | Rights::DUPLICATE.0
                | Rights::TRANSFER.0
                | ProcessRights::KILL.bits()
                | ProcessRights::SUSPEND.bits(),
        );
        sys::handle_basic(proc).ok().filter(|b| {
            b.kind == kind::PROCESS
                && b.rights & needed == needed
                && !self.procs.contains_key(&b.koid)
        })
    }

    /// End an `exec` that was not committed: the new program's connection closes, and the caller is told what was kept.
    fn drop_exec(&mut self, pid: Pid) {
        if let Some(x) = self.table.data_mut(pid).and_then(|d| d.exec.take()) {
            self.execs.remove(&x.end);
            self.core.close_conn(x.key);
            self.table.exec_abort(pid);
        }
    }

    /// `EXEC_PREPARE`: `conn` (consumed) is the server's end of the new program's connection.
    fn exec_prepare(&mut self, me: Pid, conn: u64) -> Result<(), i32> {
        self.drop_exec(me);
        let fail = |e: i32| {
            sys::handle_close(conn);
            Err(e)
        };
        let Some((end, _)) = self.free_end(conn).filter(|(e, _)| !self.ends.contains(e)) else {
            return fail(status::BAD_REQUEST);
        };
        if self.execs.reserve(1).is_err() {
            return fail(status::NO_MEMORY);
        }
        if let Err(e) = self.table.exec_prepare(me) {
            return fail(status_of(e));
        }
        let n = self.next_exec;
        self.next_exec += 1;
        let Ok(key) = self.core.try_add_conn(conn, svc::ROOT, Conn::Exec(me, n)) else {
            self.table.exec_abort(me);
            return fail(status::NO_MEMORY);
        };
        if let Some(d) = self.table.data_mut(me) {
            d.exec = Some(Exec {
                key,
                end,
                n,
                hello: None,
            });
        }
        self.execs.insert_reserved(end, me).map(drop).reserved();
        Ok(())
    }

    /// Watch `proc` as the process of `pid`: its end, and its stops.
    fn watch(&mut self, pid: Pid, proc: u64) -> bool {
        let port = self.core.port();
        let end = sys::port_bind(port, proc, signals::TERMINATED, PROC_KEY | u64::from(pid));
        if end.status != 0 {
            return false;
        }
        let stops = sys::port_bind_flags(
            port,
            proc,
            signals::STOPPED | signals::RESUMED,
            STOP_KEY | u64::from(pid),
            rt::abi::port_flags::EDGE,
        );
        if stops.status != 0 {
            sys::port_unbind(port, PROC_KEY | u64::from(pid));
            return false;
        }
        true
    }

    /// `EXEC_COMMIT`: the process of the first handle takes the caller's place under its PID. The handles are consumed. Whatever is
    /// refused leaves the caller and its PID as they were.
    fn exec_commit(&mut self, me: Pid, r: &Request, hs: &[u64]) -> Result<(), i32> {
        let proc = hs[0];
        let strings = hs.get(1).copied().unwrap_or(0);
        let fail = |e: i32| {
            close_all(hs);
            Err(e)
        };
        // (no SIGKILL has been answered, and the caller has not ended)
        let Some(old) = self
            .table
            .data(me)
            .filter(|d| d.exec.is_some() && self.table.may_commit(me))
            .map(|d| d.proc)
        else {
            return fail(status::DENIED);
        };
        let ended = |p: u64| sys::object_signals(p).a1 as u32 & signals::TERMINATED != 0;
        if old == 0 || ended(old) {
            return fail(status::DENIED);
        }
        let Some(basic) = self.bindable(proc).filter(|_| !ended(proc)) else {
            return fail(status::DENIED);
        };
        let Ok(len) = u32::try_from(r.x[2]) else {
            return fail(status::BAD_REQUEST);
        };
        let readable = u64::from(Rights::READ.0 | Rights::DUPLICATE.0);
        if strings != 0
            && !(sys::handle_basic(strings).is_ok_and(|b| b.rights & readable == readable)
                && plain_memory(strings, r.x[2]))
        {
            return fail(status::DENIED);
        }
        if self.procs.reserve(1).is_err() {
            return fail(status::NO_MEMORY);
        }
        // (the keys are the PID's: the old process's bindings go before the new one's are made, and come back if those are refused)
        let port = self.core.port();
        sys::port_unbind(port, STOP_KEY | u64::from(me));
        sys::port_unbind(port, PROC_KEY | u64::from(me));
        if !self.watch(me, proc) {
            if !self.watch(me, old) {
                // (none rather than one whose end nobody would see)
                sys::process_kill(old, -2009);
                self.drop_exec(me);
                with_table(self, |t, gone| t.exit(me, -2009, gone));
            }
            return fail(status::NO_MEMORY);
        }
        // (cannot be refused: `may_commit` was asked above, and nothing has been served since)
        let committed = self.table.exec_commit(me, r.x[0], r.x[1]).is_ok();
        let Some(d) = self.table.data_mut(me).filter(|_| committed) else {
            sys::port_unbind(port, STOP_KEY | u64::from(me));
            sys::port_unbind(port, PROC_KEY | u64::from(me));
            self.watch(me, old);
            return fail(status::DENIED);
        };
        if d.koid != d.ident {
            self.procs.remove(&d.koid);
        }
        (d.proc, d.koid) = (proc, basic.koid);
        if d.strings != 0 {
            sys::handle_close(d.strings);
        }
        (d.strings, d.argc, d.envc, d.len) = (strings, r.a, r.b, len);
        let exec = d.exec.take();
        let was = d.conn;
        if let Some(x) = &exec {
            d.conn = x.key;
        }
        // (the server ends it, once it is answered: one live process whatever became of it meanwhile, stopped or not answered)
        self.kill_after = old;
        self.procs
            .insert_reserved(basic.koid, me)
            .map(drop)
            .reserved();
        if let Some(x) = exec {
            self.execs.remove(&x.end);
            if let Some(c) = self.core.conn_mut(x.key) {
                *c = Conn::Process(me);
            }
            // (the old connection's: the new one has room, and nothing of it was fetched)
            sys::port_unbind(port, ROOM_KEY | u64::from(me));
            self.table.writable(me);
            // (a stop that came meanwhile is the new process's too, before it runs on)
            if self.table.is_stopped(me) {
                sys::process_suspend(proc);
            }
            if let Some((rq, txid)) = x.hello {
                self.hello(rq, txid, me);
            }
        }
        // (what is now neither caught nor blocked is acted on)
        self.held(me);
        // (the caller is answered by the request's own path; its connection goes after that)
        self.close_after = was;
        Ok(())
    }

    /// The answer of `HELLO`.
    fn hello(&mut self, rq: Req, txid: u32, me: Pid) {
        let Some(scope) = self.table.info(me).map(|i| i.scope) else {
            return;
        };
        let (pgid, sid) = self.table.groups_of(me, me);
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
                x: [pgid, sid, u32::from(i.depth), 0],
            });
        self.reply(rq, txid, status::OK, ans);
    }

    /// Do to the process what the table says.
    fn act(&mut self, pid: Pid, act: Act) {
        let Some(proc) = self.table.data(pid).map(|d| d.proc).filter(|&p| p != 0) else {
            return;
        };
        // (a process that is ending refuses all three, and its end is on its way)
        match act {
            Act::Nothing => {}
            Act::Kill(code) => {
                sys::process_kill(proc, code);
            }
            Act::Suspend => {
                sys::process_suspend(proc);
            }
            Act::Resume => {
                sys::process_resume(proc);
                self.held(pid);
            }
        }
    }

    /// Apply what was kept for a process until it could act (at most one pass over its 64 signals).
    fn held(&mut self, pid: Pid) {
        for _ in 0..64 {
            match self.table.held(pid) {
                Some(a) => self.act(pid, a),
                None => return,
            }
        }
    }

    /// What `m` is written as: its kind, its two words, whether a child's entry is gone with it, and the koid of that child's process.
    fn words(&self, m: Message) -> (i32, u32, u32, bool, u64) {
        match m {
            // (its sender and value are added by `words_of`)
            Message::Signal(s) => (push::SIGNAL, s, 0, false, 0),
            Message::Queued { sig, n } => (push::QUEUED, sig, 0, false, u64::from(n)),
            Message::Ppid(p) => (push::PPID, p, 0, false, 0),
            Message::Pgrp(p) => (push::PGRP, p, 0, false, 0),
            Message::Exited {
                child,
                code,
                released,
            } => {
                let koid = self.table.data(child).map_or(0, |d| d.koid);
                (push::EXITED, child, code as u32, released, koid)
            }
            // (in the place of a koid: the number of the stop or going on)
            Message::Stopped { child, sig, turn } => {
                (push::STOPPED, child, sig, false, u64::from(turn))
            }
            Message::Continued { child, turn } => {
                (push::CONTINUED, child, 0, false, u64::from(turn))
            }
            Message::Gone { child } => (push::GONE, child, 0, false, 0),
            // (in the place of a koid: the chain's number)
            Message::ChainEnded { tag } => (push::CHAIN_ENDED, 0, 0, false, tag),
            Message::Moved { child, pgrp } => (push::MOVED, child, pgrp, false, 0),
            // (never written)
            Message::Ask => (0, 0, 0, false, 0),
        }
    }

    /// [`Self::words`] of `m` as owed to `pid`, with what `siginfo` says of a signal; the records of a queued one go into `records`,
    /// and how many bytes of it they take.
    fn words_of(
        &self,
        pid: Pid,
        m: Message,
        records: &mut [u8; pid::BATCH_BYTES],
    ) -> ((i32, u32, u32, bool, u64), usize) {
        let mut w = self.words(m);
        let mut len = 0;
        match m {
            Message::Signal(s) => {
                let i = self.table.siginfo(pid, s);
                (w.1, w.2, w.4) = (s | u32::from(i.code as u8) << 8, i.sender, i.value);
            }
            Message::Queued { sig, n } => {
                w.2 = self.table.records(pid, sig, n, &mut |r| {
                    if let Some(out) = records.get_mut(len..len + pid::RECORD_BYTES) {
                        out[0..4].copy_from_slice(&r.code.to_le_bytes());
                        out[4..8].fill(0);
                        out[8..16].copy_from_slice(&r.value.to_le_bytes());
                        len += pid::RECORD_BYTES;
                    }
                });
                w.4 = (len / pid::RECORD_BYTES) as u64;
                // (the last of this batch is not the last queued: the client looks for the next before it goes on)
                w.3 = self.table.behind(pid, sig, n);
            }
            _ => {}
        }
        (w, len)
    }

    /// `QUEUE`: the handles of a new stash, if any, are consumed.
    fn queue(&mut self, rq: Req, r: &Request, me: Pid, hs: &[u64]) {
        let txid = r.txid;
        let mut stash = None;
        if let [tx, rx] = *hs {
            // (the two ends of one channel, neither the other end of one that is held here: that one would never say PEER_CLOSED)
            let (a, b) = (sys::koids(tx), sys::koids(rx));
            let chan = Chan {
                tx,
                rx,
                koids: [a.a1 as u64, b.a1 as u64],
            };
            let pair = a.status == 0 && b.status == 0 && a.a1 == b.a2 && a.a2 == b.a1;
            let channel = |h| sys::handle_basic(h).is_ok_and(|i| i.kind == kind::CHANNEL);
            let held = |k: usize| {
                let k = k as u64;
                self.core.serves(k) || self.ends.contains(&k) || self.table.holds_end(k)
            };
            if !pair || !channel(tx) || !channel(rx) || held(a.a1) || held(b.a1) {
                return self.reply(rq, txid, status::BAD_REQUEST, Answer::default());
            }
            // (no fixed count: the sender's job bounds what is queued)
            if sys::channel_set_capacity(rx, 1 << 62).status != 0 {
                return self.reply(rq, txid, status::DENIED, Answer::default());
            }
            stash = Some(chan);
        }
        let sent = self
            .table
            .sigqueue(me, r.a, r.b, r.x[1] as u32 as i32, r.x[0], &mut stash);
        let (st, a) = match sent {
            Ok(Sent::Queued) => (status::OK, disposition::KEPT),
            Ok(Sent::Told(d, act)) => {
                self.act(r.a, act);
                (status::OK, disposition_of(d))
            }
            Ok(Sent::NeedStash) => (status::NEED_STASH, 0),
            Ok(Sent::Limit) => (status::LIMIT, 0),
            Err(e) => (status_of(e), 0),
        };
        // (what it queued for itself is in its connection before the answer)
        self.pump();
        let ans = Answer {
            a,
            ..Answer::default()
        };
        self.reply(rq, txid, st, ans);
    }

    /// Write what is owed to the connections, as far as they have room. One whose write is refused for memory or quota, which no event
    /// says is back, is held: it is told by a signal bit, which takes none, to ask (`FETCH`).
    fn pump(&mut self) {
        // (a kept reply is in no queue with these, and `kill` of the caller itself must find its signal there when it is answered)
        for _ in 0..WRITES_A_TURN {
            let Some((pid, m)) = self.table.next_message() else {
                return;
            };
            self.write(pid, m);
        }
    }

    /// Write `pid` what is owed to it, ahead of the others: the answer that follows finds it there.
    fn pump_for(&mut self, pid: Pid) {
        for _ in 0..WRITES_A_TURN {
            // (a connection that would not take the last one says so: it is not tried again)
            let Some(m) = self.table.message_for(pid) else {
                return;
            };
            if !self.write(pid, m) {
                return;
            }
        }
    }

    /// Write `m` to `pid`'s connection. False: nothing more is to be written to it now.
    fn write(&mut self, pid: Pid, m: Message) -> bool {
        let Some(ch) = self
            .table
            .data(pid)
            .and_then(|d| self.core.channel_of(d.conn))
        else {
            self.table.blocked(pid);
            return false;
        };
        if m == Message::Ask {
            // (a client that has gone, or that kept the right from the server, hears nothing)
            sys::object_signal_peer(ch, 0, pid::ASK);
            with_table(self, |t, gone| t.written(pid, m, gone));
            // (nothing more until it has asked)
            return false;
        }
        let mut out = [0u8; pid::MAX_REPLY_BYTES];
        let mut records = [0u8; pid::BATCH_BYTES];
        let ((status, a, b, released, koid), len) = self.words_of(pid, m, &mut records);
        let head = Reply {
            txid: 0,
            status,
            a,
            b,
            x: [u32::from(released), koid as u32, (koid >> 32) as u32, 0],
        }
        .to_bytes();
        out[..head.len()].copy_from_slice(&head);
        out[head.len()..head.len() + len].copy_from_slice(&records[..len]);
        let bytes = &out[..head.len() + len];
        use rt::abi::status::Status;
        match sys::channel_write(ch, bytes.as_ptr(), bytes.len(), core::ptr::null(), 0).status() {
            Some(Status::Ok) => {
                with_table(self, |t, gone| t.written(pid, m, gone));
                return true;
            }
            Some(Status::ShouldWait) => {
                self.table.blocked(pid);
                let key = ROOM_KEY | u64::from(pid);
                sys::port_unbind(self.core.port(), key);
                let w = sys::port_bind_flags(
                    self.core.port(),
                    ch,
                    signals::WRITABLE,
                    key,
                    rt::abi::port_flags::ONESHOT,
                );
                if w.status != 0 {
                    self.table.hold(pid);
                }
            }
            Some(Status::NoMemory | Status::Quota) => self.table.hold(pid),
            // (the client has gone)
            _ => self.table.blocked(pid),
        }
        false
    }

    /// One slice of the oldest walk; the answer when it is done.
    fn walk(&mut self) {
        let Some(mut w) = self.walks.pop_front() else {
            return;
        };
        let mut members = [0u32; MEMBERS_A_TURN];
        let mut n = 0;
        let next = self
            .table
            .walk(w.target, w.after, MEMBERS_A_TURN, &mut |p| {
                members[n] = p;
                n += 1;
            });
        for &p in &members[..n] {
            // (everyone is not the sender; a member out of its view is not there for it)
            if matches!(w.target, Target::Scope(_)) && (p == w.caller || p == INIT)
                || !self.table.sees(w.caller, p)
            {
                continue;
            }
            w.found = true;
            if w.sig != 0 {
                let a = self.table.raise_from(w.caller, p, w.sig);
                self.act(p, a);
            }
        }
        match next {
            Some(c) => {
                w.after = c;
                // (room was made when it was taken off)
                if self.walks.try_push_back(w).is_err() {
                    debug_assert!(false, "a walk put back");
                }
            }
            None => {
                self.pump();
                let st = if w.found {
                    status::OK
                } else {
                    status::NO_PROCESS
                };
                self.reply(w.rq, w.txid, st, Answer::default());
            }
        }
    }

    /// `SIGNAL`: one process at once, a group or everyone by turns.
    fn signal(&mut self, rq: Req, r: &Request, me: Pid, scope: ScopeId) {
        let txid = r.txid;
        let fail = |s: &mut Pidd, st: i32| s.reply(rq, txid, st, Answer::default());
        if r.b > 64 {
            return fail(self, status::BAD_REQUEST);
        }
        let to = r.a as i32;
        if r.flags & pid::signal::DEFAULT != 0 {
            let a = self.table.raise_default(me, r.b);
            self.pump();
            self.reply(rq, txid, status::OK, Answer::default());
            // (after the answer: the caller parks as its call returns)
            return self.act(me, a);
        }
        let one = if r.flags & pid::signal::KOID != 0 {
            match self.procs.get(&r.x[0]) {
                Some(&p) => Some(p),
                None => return fail(self, status::NO_PROCESS),
            }
        } else {
            (to > 0).then_some(to as Pid)
        };
        if let Some(to) = one {
            return match self.table.signal(me, to, r.b) {
                Ok((d, a)) => {
                    self.act(to, a);
                    self.pump();
                    let a = disposition_of(d);
                    self.reply(
                        rq,
                        txid,
                        status::OK,
                        Answer {
                            a,
                            ..Answer::default()
                        },
                    );
                }
                Err(e) => fail(self, status_of(e)),
            };
        }
        let target = match to {
            0 => Target::Group(self.table.info(me).map_or(0, |i| i.pgid)),
            -1 => Target::Scope(scope),
            // (a group the caller names must be one it sees, whoever of it it sees)
            g if self.table.sees_group(me, g.unsigned_abs()) => Target::Group(g.unsigned_abs()),
            _ => return fail(self, status::NO_PROCESS),
        };
        // (only a call can be answered after its turns, and only calls bound how many there are)
        if rq.rid == 0 {
            return;
        }
        let w = Walk {
            rq,
            txid,
            caller: me,
            target,
            sig: r.b,
            after: 0,
            found: false,
        };
        if self.walks.try_push_back(w).is_err() {
            fail(self, status::NO_MEMORY);
        }
    }

    /// `TICKET`: the handle is consumed.
    fn ticket(&mut self, me: Pid, ch: u64, at: u64) -> Result<(), i32> {
        let fail = |e: i32| {
            sys::handle_close(ch);
            Err(e)
        };
        let Some((end_koid, koid)) = self.free_end(ch) else {
            return fail(status::BAD_REQUEST);
        };
        if koid == 0
            || self.tickets.contains_key(&koid)
            || self.tokens.contains_key(&koid)
            || self.ends.contains(&end_koid)
        {
            return fail(status::BAD_REQUEST);
        }
        if self.tickets.reserve(1).is_err()
            || self.ticket_numbers.reserve(1).is_err()
            || self.ends.try_insert(end_koid).is_err()
        {
            return fail(status::NO_MEMORY);
        }
        let number = self.next_ticket;
        self.next_ticket += 1;
        let b = sys::port_bind(
            self.core.port(),
            ch,
            signals::PEER_CLOSED,
            TICKET_KEY | number,
        );
        if b.status != 0 {
            self.ends.remove(&end_koid);
            return fail(status::NO_MEMORY);
        }
        let t = Ticket {
            end: ch,
            end_koid,
            number,
            pid: me,
            serial: self.table.serial(me),
            at,
        };
        self.tickets.insert_reserved(koid, t).map(drop).reserved();
        self.ticket_numbers
            .insert_reserved(number, koid)
            .map(drop)
            .reserved();
        Ok(())
    }

    /// The ticket whose client end has this koid, gone from the books.
    fn take_ticket(&mut self, koid: u64) -> Option<(Pid, u64, u64)> {
        let t = self.tickets.remove(&koid)?;
        self.ticket_numbers.remove(&t.number);
        self.ends.remove(&t.end_koid);
        sys::port_unbind(self.core.port(), TICKET_KEY | t.number);
        sys::handle_close(t.end);
        Some((t.pid, t.serial, t.at))
    }

    /// `TERMINAL`: the session `leader` leads gets a terminal, whose signals arrive on `ch` (consumed).
    fn terminal(&mut self, from: Pid, leader: Pid, ch: u64) -> Result<(), i32> {
        let fail = |e: i32| {
            sys::handle_close(ch);
            Err(e)
        };
        // (whoever holds the other end signals the session's foreground: the system's own services alone set one up)
        if self.table.info(from).map(|i| i.scope) != Some(ROOT_SCOPE) {
            return fail(status::DENIED);
        }
        let Some((end_koid, peer)) = self.free_end(ch) else {
            return fail(status::BAD_REQUEST);
        };
        // (the server clears the bits on its own end, and hears of the other end's closing)
        let Ok(basic) = sys::handle_basic(ch) else {
            return fail(status::BAD_REQUEST);
        };
        let needed = u64::from(Rights::SIGNAL.0 | Rights::WAIT.0);
        if basic.kind != kind::CHANNEL || basic.rights & needed != needed || peer == 0 {
            return fail(status::BAD_REQUEST);
        }
        if self.terminals.reserve(1).is_err() || self.ends.try_insert(end_koid).is_err() {
            return fail(status::NO_MEMORY);
        }
        let page = sys::vmo_create(1);
        if page.status != 0 {
            self.ends.remove(&end_koid);
            return fail(status::NO_MEMORY);
        }
        let page = page.a1 as u64;
        let fail = |e: i32| {
            sys::handle_close(page);
            fail(e)
        };
        let term = match self.table.open_terminal(leader) {
            Ok(t) => t,
            Err(e) => {
                self.ends.remove(&end_koid);
                return fail(status_of(e));
            }
        };
        let b = sys::port_bind(
            self.core.port(),
            ch,
            proto::pid::ttysig::ALL | signals::PEER_CLOSED,
            TTY_KEY | term,
        );
        if b.status != 0 {
            self.table.close_terminal(term);
            self.ends.remove(&end_koid);
            return fail(status::NO_MEMORY);
        }
        let made = Terminal {
            ch,
            end_koid,
            page,
            gen: 0,
            shown: (0, false),
        };
        self.terminals
            .insert_reserved(term, made)
            .map(drop)
            .reserved();
        self.show_ttys();
        Ok(())
    }

    /// Write what has changed of the terminals into their pages, and ring the generation's bit on `consoled`'s end, which mirrors it to the
    /// readers asleep on the terminal. Done before a caller that changed it is answered, so that the job it starts finds the page saying so.
    fn show_ttys(&mut self) {
        use proto::pid::{ttygen, ttypage};
        while let Some(term) = self.table.take_changed() {
            let now = self.table.tty_state(term);
            let Some(t) = self.terminals.get_mut(&term) else {
                continue;
            };
            if t.shown == now {
                continue;
            }
            let moved = t.shown.0 != now.0;
            t.shown = now;
            let write = |at: usize, v: u32| {
                // (the page is this server's own, committed by the first write and never taken away: a refusal of that write leaves a
                // reader to ask, which it does whenever the page says it is in the background)
                sys::vmo_write_all(t.page, at as u64, &v.to_le_bytes());
            };
            write(ttypage::FG, now.0);
            write(ttypage::TOSTOP, u32::from(now.1));
            if moved {
                t.gen = t.gen.wrapping_add(1);
                // (after the group is written: a reader looks at the bits first)
                sys::object_signal_peer(t.ch, ttygen::ALL, ttygen::bits(t.gen));
            }
        }
    }

    /// `LISTEN`: both handles are consumed.
    fn listen(&mut self, me: Pid, held: u64, life: u64) -> Result<(), i32> {
        let ids = sys::koids(held);
        let is_channel = |h| sys::handle_basic(h).is_ok_and(|b| b.kind == kind::CHANNEL);
        let channel = is_channel(held);
        // (what shows that the caller holds the end; the server keeps none of it, or the channel would never be seen to close)
        sys::handle_close(held);
        let fail = |e: i32| {
            sys::handle_close(life);
            Err(e)
        };
        let koid = ids.a1 as u64;
        let Some((end_koid, peer)) = self.free_end(life) else {
            return fail(status::BAD_REQUEST);
        };
        // (the life is a channel end whose other the caller keeps, and an end is kept once: else the record would never go, or one object
        // of the caller's would pay for any number)
        if ids.status != 0
            || !channel
            || koid == 0
            || peer == koid
            || peer == 0
            || !is_channel(life)
            || self.ends.contains(&end_koid)
        {
            return fail(status::BAD_REQUEST);
        }
        if self.listeners.reserve(1).is_err()
            || self.listener_numbers.reserve(1).is_err()
            || self.ends.try_insert(end_koid).is_err()
        {
            return fail(status::NO_MEMORY);
        }
        let number = self.next_ticket;
        self.next_ticket += 1;
        let b = sys::port_bind(
            self.core.port(),
            life,
            signals::PEER_CLOSED,
            LISTEN_KEY | number,
        );
        if b.status != 0 {
            self.ends.remove(&end_koid);
            return fail(status::NO_MEMORY);
        }
        // (the registration before is dropped only once this one cannot fail)
        self.unlisten(koid);
        let l = Listener {
            end: life,
            end_koid,
            number,
            pid: me,
            serial: self.table.serial(me),
        };
        self.listeners.insert_reserved(koid, l).map(drop).reserved();
        self.listener_numbers
            .insert_reserved(number, koid)
            .map(drop)
            .reserved();
        Ok(())
    }

    /// The terminal's channel has something to say: the keys pressed on it, a hang-up, or its end.
    fn terminal_signals(&mut self, term: TermId) {
        use proto::pid::ttysig;
        let Some(&Terminal {
            ch, end_koid, page, ..
        }) = self.terminals.get(&term)
        else {
            return;
        };
        let seen = sys::object_signals(ch).a1 as u32;
        let asked = seen & ttysig::ALL;
        if asked != 0 {
            // (cleared before it is acted on: what is set from here on is another packet)
            sys::object_signal(ch, asked, 0);
        }
        // (the escape key first: it is what gets a user out of the rest)
        for (bit, key) in [
            (ttysig::KILL, Key::Kill),
            (ttysig::INT, Key::Int),
            (ttysig::QUIT, Key::Quit),
            (ttysig::TSTP, Key::Tstp),
        ] {
            if asked & bit != 0 {
                self.table.tty_signal(term, key);
            }
        }
        if asked & ttysig::HUP != 0 {
            if let Some((leader, act)) = self.table.tty_hangup(term) {
                self.act(leader, act);
            }
        }
        if seen & signals::PEER_CLOSED != 0 {
            sys::port_unbind(self.core.port(), TTY_KEY | term);
            sys::handle_close(ch);
            self.ends.remove(&end_koid);
            sys::handle_close(page);
            self.terminals.remove(&term);
            self.table.close_terminal(term);
        }
    }

    /// One slice of what the table has queued for groups: the terminal's signals and those of orphaned groups.
    fn signal_groups(&mut self) {
        for _ in 0..MEMBERS_A_TURN {
            let Some((pid, act)) = self.table.tty_step() else {
                return;
            };
            self.act(pid, act);
        }
    }

    /// Forget who listens on the end of koid `koid`.
    fn unlisten(&mut self, koid: u64) {
        let Some(l) = self.listeners.remove(&koid) else {
            return;
        };
        self.listener_numbers.remove(&l.number);
        self.ends.remove(&l.end_koid);
        sys::port_unbind(self.core.port(), LISTEN_KEY | l.number);
        sys::handle_close(l.end);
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
        if let Conn::Exec(p, n) = conn {
            // (held until the commit; anything else, a second one included, is refused)
            let x = self
                .table
                .data_mut(p)
                .and_then(|d| d.exec.as_mut())
                .filter(|x| x.n == n && x.hello.is_none() && r.op == op::HELLO && rq.rid != 0);
            return match x {
                Some(x) => x.hello = Some((rq, txid)),
                None => denied(self),
            };
        }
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
                let res = self.reserve(me, r.flags, r.x[0], hs[0], hs[1]);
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
                if r.flags & pid::hello::NO_EVENTS != 0 {
                    self.table.no_events(me);
                }
                if r.flags & pid::hello::SETS != 0 {
                    if let Err(e) = self.table.set_sets(me, r.x[0], r.x[1], r.x[2]) {
                        return done(self, Err(status_of(e)));
                    }
                }
                self.hello(rq, txid, me);
                // (what was kept and is in no set now is acted on: a signal unblocked before it was written)
                self.held(me);
            }
            op::SETS => {
                let res = self.table.set_sets(me, r.x[0], r.x[1], r.x[2]);
                // (before the answer: what a signal unblocked here does is done as the call returns)
                self.held(me);
                done(self, res.map_err(status_of));
            }
            op::SIGNAL => self.signal(rq, &r, me, scope),
            op::QUEUE => self.queue(rq, &r, me, hs),
            op::SETPGID => {
                let res = self.table.setpgid(me, r.a, r.b);
                self.pump();
                done(self, res.map_err(status_of));
            }
            op::SETSID => {
                let res = self.table.setsid(me).map_err(status_of);
                let st = res.err().unwrap_or(status::OK);
                let a = res.unwrap_or(0);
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
            op::GETPG => {
                let of = if r.a == 0 { me } else { r.a };
                match self.table.info(of).filter(|_| self.table.sees(me, of)) {
                    Some(_) => {
                        let (pgid, sid) = self.table.groups_of(me, of);
                        let ans = Answer {
                            a: 0,
                            b: 0,
                            x: [pgid, sid, 0, 0],
                        };
                        self.reply(rq, txid, status::OK, ans);
                    }
                    None => done(self, Err(status::NO_PROCESS)),
                }
            }
            op::ACK => {
                self.table.ack(me, r.x[0]);
                if rq.rid != 0 {
                    // (asked as a call: what the acknowledgement let through is in the connection before the answer)
                    self.pump_for(me);
                    done(self, Ok(()));
                }
            }
            op::RETURN => {
                self.table
                    .returned(me, r.x[0].min(64) as u32, r.x[1].min(64) as u32);
                if rq.rid != 0 {
                    done(self, Ok(()));
                }
            }
            op::PIDFD => {
                let found = self
                    .table
                    .data(r.a)
                    .filter(|_| self.table.sees(me, r.a))
                    .filter(|d| d.proc != 0)
                    .map(|d| (d.proc, d.ident));
                let Some((proc, ident)) = found else {
                    return done(self, Err(status::NO_PROCESS));
                };
                let d = sys::handle_duplicate(
                    proc,
                    // (DUPLICATE: a pidfd goes to a program its holder starts)
                    Rights::INSPECT.0 | Rights::WAIT.0 | Rights::TRANSFER.0 | Rights::DUPLICATE.0,
                );
                if d.status != 0 {
                    return done(self, Err(status::NO_MEMORY));
                }
                let ans = Answer {
                    x: [ident as u32, (ident >> 32) as u32, 0, 0],
                    ..Answer::default()
                };
                self.reply_with(rq, txid, ans, &[], &[d.a1 as u64]);
            }
            op::EXEC_PREPARE => {
                let res = self.exec_prepare(me, hs[0]);
                done(self, res);
            }
            op::EXEC_COMMIT => {
                let res = self.exec_commit(me, &r, hs);
                done(self, res);
                let replaced = core::mem::take(&mut self.kill_after);
                if replaced != 0 {
                    sys::process_kill(replaced, 0);
                    sys::handle_close(replaced);
                }
                let old = core::mem::take(&mut self.close_after);
                if old != 0 {
                    self.core.close_conn(old);
                }
            }
            op::EXEC_ABORT => {
                self.drop_exec(me);
                // (before the answer: what was kept is there as the call returns)
                self.held(me);
                self.pump();
                done(self, Ok(()));
            }
            op::EXEC_WHO => {
                match self
                    .execs
                    .get(&r.x[0])
                    .copied()
                    .filter(|&p| self.table.sees(me, p))
                {
                    Some(a) => self.reply(
                        rq,
                        txid,
                        status::OK,
                        Answer {
                            a,
                            ..Answer::default()
                        },
                    ),
                    None => done(self, Err(status::NO_PROCESS)),
                }
            }
            op::FETCH => {
                let have = r.x[0] as u32;
                let mut got = (None, have);
                with_table(self, |t, gone| got = t.fetch(me, have, gone));
                let mut records = [0u8; pid::BATCH_BYTES];
                let (ans, len) = got.0.map_or_else(Default::default, |m| {
                    let ((kind, a, b, released, koid), len) = self.words_of(me, m, &mut records);
                    let ans = Answer {
                        a: kind as u32 | u32::from(released) << 31,
                        b: a,
                        x: [b, koid as u32, (koid >> 32) as u32, got.1],
                    };
                    (ans, len)
                });
                self.reply_with(rq, txid, ans, &records[..len], &[]);
            }
            op::LISTEN => {
                let res = self.listen(me, hs[0], hs[1]);
                done(self, res);
            }
            op::LISTENER => {
                let pid = self
                    .listeners
                    .get(&r.x[0])
                    .filter(|l| self.table.serial(l.pid) == l.serial && self.table.sees(me, l.pid))
                    .map(|l| l.pid);
                match pid {
                    Some(a) => self.reply(
                        rq,
                        txid,
                        status::OK,
                        Answer {
                            a,
                            ..Answer::default()
                        },
                    ),
                    None => done(self, Err(status::NO_PROCESS)),
                }
            }
            op::TICKET => {
                let res = self.ticket(me, hs[0], r.x[0]);
                done(self, res);
            }
            op::WHO => {
                let ids = sys::koids(hs[0]);
                let pid = (ids.status == 0)
                    .then(|| self.take_ticket(ids.a1 as u64))
                    .flatten();
                close_all(hs);
                let pid = pid
                    .filter(|&(p, serial, at)| at == r.x[0] && self.table.serial(p) == serial)
                    .map(|t| t.0);
                match pid.filter(|&p| self.table.sees(me, p)) {
                    Some(a) => self.reply(
                        rq,
                        txid,
                        status::OK,
                        Answer {
                            a,
                            ..Answer::default()
                        },
                    ),
                    None => done(self, Err(status::NO_PROCESS)),
                }
            }
            op::CHILDREN => self.children(rq, txid, me, r.a),
            op::ENDED => {
                if !self.table.end_reserved(me, r.a, r.b as i32) {
                    return done(self, Err(status::NO_PROCESS));
                }
                // (there is nothing to bind: the token goes)
                let port = self.core.port();
                if let Some(d) = self.table.data_mut(r.a).filter(|d| d.token != 0) {
                    sys::port_unbind(port, TOKEN_KEY | u64::from(r.a));
                    sys::handle_close(d.token);
                    self.tokens.remove(&d.token_koid);
                    self.ends.remove(&d.token_end);
                    d.token = 0;
                }
                done(self, Ok(()));
            }
            op::REAP if r.flags & pid::reap::TOOK != 0 => {
                self.table.took(me, r.a, r.x[1] as u32);
                // (written, not called: nothing to answer)
                if rq.rid != 0 {
                    done(self, Ok(()));
                }
            }
            op::REAP => {
                // (the process the client names by its koid, not whatever has the number now)
                let other = r.x[0] != 0
                    && self
                        .table
                        .data(r.a)
                        .is_some_and(|d| d.koid != r.x[0] && d.ident != r.x[0]);
                if !other {
                    with_table(self, |t, gone| t.reap(me, r.a, gone));
                }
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
            op::TERMINAL => {
                let res = self.terminal(me, r.a, hs[0]);
                done(self, res);
            }
            op::TCSETPGRP => {
                match self
                    .table
                    .tcsetpgrp(me, r.a, r.flags & pid::tcset::BLOCKS_TTOU != 0)
                {
                    Ok(Tcset::Set(_)) => {
                        self.show_ttys();
                        done(self, Ok(()))
                    }
                    Ok(Tcset::Background) => {
                        // (before the answer: a caller that SIGTTOU stops parks as its call returns, and one that catches it finds it there)
                        self.signal_groups();
                        self.pump();
                        done(self, Err(status::BACKGROUND));
                    }
                    Err(e) => done(self, Err(status_of(e))),
                }
            }
            op::TTYCHECK => {
                let res = self.table.tty_check(
                    me,
                    r.flags & pid::ttycheck::WRITE != 0,
                    r.flags & pid::ttycheck::BLOCKS != 0,
                );
                match res {
                    Ok(false) => done(self, Ok(())),
                    Ok(true) => {
                        // (before the answer, as for `TCSETPGRP`)
                        self.signal_groups();
                        self.pump();
                        done(self, Err(status::BACKGROUND));
                    }
                    Err(e) => done(self, Err(status_of(e))),
                }
            }
            op::TTYSET => {
                let res = self.table.set_tostop(me, r.a != 0).map_err(status_of);
                self.show_ttys();
                done(self, res);
            }
            op::TTYPAGE => {
                let term = match self.table.tty_of(me) {
                    Ok(t) => t,
                    Err(e) => return done(self, Err(status_of(e))),
                };
                let Some(page) = self.terminals.get(&term).map(|t| t.page) else {
                    return done(self, Err(status::NO_TERMINAL));
                };
                let view = sys::handle_duplicate(
                    page,
                    Rights::READ.0 | rt::abi::rights::VmoRights::MAP.bits() | Rights::TRANSFER.0,
                );
                if view.status != 0 {
                    return done(self, Err(status::NO_MEMORY));
                }
                self.reply_with(rq, txid, Answer::default(), &[], &[view.a1 as u64]);
            }
            op::TCGETPGRP => {
                let res = self.table.tcgetpgrp(me).map_err(status_of);
                let st = res.err().unwrap_or(status::OK);
                let a = res.unwrap_or(0);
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
            _ => denied(self),
        }
    }

    /// `CHILDREN`: a page of `me`'s children from `cursor`.
    fn children(&mut self, rq: Req, txid: u32, me: Pid, cursor: Pid) {
        let none = Child {
            pid: 0,
            pgrp: 0,
            turn: 0,
            state: ChildState::Running,
        };
        let mut page = [none; child::PER_REPLY];
        let mut n = 0;
        let next = self
            .table
            .children_page(me, cursor, child::PER_REPLY, &mut |c| {
                page[n] = c;
                n += 1;
            });
        let mut payload = [0u8; child::PER_REPLY * child::BYTES];
        for (c, out) in page[..n]
            .iter()
            .zip(payload.as_chunks_mut::<{ child::BYTES }>().0)
        {
            let mut rec = child::Record {
                pid: c.pid,
                pgrp: c.pgrp,
                turn: c.turn,
                koid: self.table.data(c.pid).map_or(0, |d| d.ident),
                ..child::Record::default()
            };
            match c.state {
                ChildState::Reserved | ChildState::Running => rec.state = child::RUNNING,
                ChildState::Stopped { sig, told } => {
                    (rec.state, rec.sig, rec.told) = (child::STOPPED, sig as u8, told);
                }
                ChildState::Continued => rec.state = child::CONTINUED,
                ChildState::Ended(code) => (rec.state, rec.code) = (child::ENDED, code),
            }
            *out = rec.to_bytes();
        }
        let ans = Answer {
            a: n as u32,
            b: 0,
            x: [next, 0, 0, 0],
        };
        self.reply_with(rq, txid, ans, &payload[..n * child::BYTES], &[]);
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
        self.drop_exec(pid);
        self.end_unstarted(pid);
        with_table(self, |t, gone| t.exit(pid, code.a1 as i64 as i32, gone));
    }

    /// `parent` has ended. A `fork` child it never started never will be, and our handle keeps it, with every handle it was given: it
    /// is ended (SV2). (One that was only reserved goes as its token closes with the parent.)
    fn end_unstarted(&mut self, parent: Pid) {
        let Some((child, serial)) = self.table.data(parent).map(|d| d.forking) else {
            return;
        };
        // (the number may be another's by now)
        if self.table.serial(child) != serial {
            return;
        }
        let Some(proc) = self.table.data(child).map(|d| d.proc).filter(|&p| p != 0) else {
            return;
        };
        // (one stopped before it was started says SUSPENDED, and has run for no time)
        use rt::abi::info::state;
        let unstarted = sys::process_record(proc)
            .is_ok_and(|r| r.state == state::NEW || r.state == state::SUSPENDED && r.cpu_ns == 0);
        if unstarted {
            // (nobody is told of a child that never was)
            with_table(self, |t, gone| {
                t.reap(parent, child, gone);
            });
            sys::process_kill(proc, -1);
        }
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
        if let Conn::Process(p) = conn {
            // (a client that asks has read, or has room by now)
            self.table.writable(p);
        }
        self.serve(rq, r, conn, hs);
        self.pump();
    }

    /// The connection of a process that has ended (or whose holder closed it): the entry stays. A new program's, closed before the commit
    /// (it could not be started, or it ended), ends the `exec`.
    fn closed(&mut self, conn: Conn) {
        if let Conn::Exec(p, n) = conn {
            if self
                .table
                .data(p)
                .is_some_and(|d| d.exec.as_ref().is_some_and(|x| x.n == n))
            {
                self.drop_exec(p);
                self.held(p);
                self.pump();
            }
        }
    }

    fn other_event(&mut self, key: u64, observed: u32) {
        let pid = key as u32;
        match key & KIND {
            k if k == TOKEN_KEY & KIND => {
                if observed & signals::PEER_CLOSED != 0 {
                    // (once: an entry that stays to tell its parent of this is not heard of again)
                    sys::port_unbind(self.core.port(), key);
                    // (the token is closed unused: the reservation goes)
                    with_table(self, |t, gone| t.cancel(pid, gone));
                }
            }
            k if k == PROC_KEY & KIND => {
                if observed & signals::TERMINATED != 0 {
                    self.ended(pid);
                }
            }
            k if k == STOP_KEY & KIND => {
                // (someone with a handle stopped it or let it go on. A packet's bits are all that rose since the last one, so both may be
                // there: what it is now is asked, never taken from the packet)
                let proc = self.table.data(pid).map_or(0, |d| d.proc);
                if observed & (signals::STOPPED | signals::RESUMED) != 0 && proc != 0 {
                    let stopped = sys::object_signals(proc).a1 as u32 & signals::STOPPED != 0;
                    self.table.stopped(pid, stopped);
                    if !stopped {
                        self.held(pid);
                    }
                }
            }
            k if k == ROOM_KEY & KIND => {
                sys::port_unbind(self.core.port(), key);
                self.table.writable(pid);
            }
            k if k == TTY_KEY & KIND => self.terminal_signals(key & !KIND),
            k if k == LISTEN_KEY & KIND => {
                if let Some(&koid) = self.listener_numbers.get(&(key & !KIND)) {
                    self.unlisten(koid);
                }
            }
            k if k == TICKET_KEY & KIND => {
                if let Some(&koid) = self.ticket_numbers.get(&(key & !KIND)) {
                    self.take_ticket(koid);
                }
            }
            _ => {}
        }
        self.pump();
    }

    fn next_deadline(&mut self) -> Option<u64> {
        if self.table.busy()
            || self.table.owed()
            || self.table.signalling()
            || !self.walks.is_empty()
        {
            Some(0)
        } else {
            None
        }
    }

    fn tick(&mut self) {
        if self.table.busy() {
            with_table(self, |t, gone| t.step(ORPHANS_A_TURN, gone));
        }
        self.signal_groups();
        self.show_ttys();
        self.walk();
        self.pump();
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
        table: Table::with_queues(Data::default())
            .map_err(|_| falloc::NoMemory)
            .or_abort("the process table"),
        tokens: FMap::new(),
        ends: FSet::new(),
        procs: FMap::new(),
        execs: FMap::new(),
        next_exec: 1,
        close_after: 0,
        kill_after: 0,
        walks: FDeque::new(),
        tickets: FMap::new(),
        ticket_numbers: FMap::new(),
        next_ticket: 1,
        terminals: FMap::new(),
        listeners: FMap::new(),
        listener_numbers: FMap::new(),
    };
    let Some(key) = d.core.add_conn(root, svc::ROOT, Conn::Process(INIT)) else {
        return 5;
    };
    if let Some(data) = d.table.data_mut(INIT) {
        data.conn = key;
    }
    service::run(&mut d)
}
