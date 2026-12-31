//! The client side of the process server (SGN6, `proto::pid`): what a program, a launcher and `procd` ask `pidd`, and the [`Gate`] a new process
//! is bound through before it starts.
//!
//! Every call is one `channel_call` with no deadline: `pidd` is a service of this machine that never waits for a client, so a call ends with its
//! answer or with `PEER_CLOSED`. An error is `pidd`'s status (positive, `proto::pid::status`) or a kernel status (negative).

use crate::sys;
use abi::rights::{ProcessRights, Rights};
use abi::signals;
use abi::status::Status;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use proto::pid::{self, op, Reply, Request};

/// What the handle of a process that is bound may do: `pidd` waits for its end, names it, and (SGN7) signals and stops it.
fn bound_rights() -> u32 {
    Rights::WAIT.0
        | Rights::INSPECT.0
        | ProcessRights::KILL.bits()
        | ProcessRights::SUSPEND.bits()
        | Rights::DUPLICATE.0
        | Rights::TRANSFER.0
}

/// The kernel status that stands for a `pidd` status where one is wanted.
pub fn kernel_status(e: i32) -> i32 {
    match e {
        pid::status::NO_MEMORY => Status::NoMemory.code(),
        pid::status::DENIED | pid::status::BAD_REQUEST => Status::AccessDenied.code(),
        pid::status::PERMISSION | pid::status::ACCESS => Status::AccessDenied.code(),
        pid::status::NO_PROCESS | pid::status::NO_TERMINAL => Status::InvalidArgs.code(),
        pid::status::BACKGROUND | pid::status::ORPHANED => Status::AccessDenied.code(),
        pid::status::TOO_DEEP | pid::status::FULL => Status::Quota.code(),
        e => e,
    }
}

/// One call: the reply, the handles it carried and the bytes of its payload past the fixed part. `send` is consumed by a call that goes out.
fn call(
    ch: u64,
    req: &Request,
    send: &[u64],
    got: &mut [u64],
    rep: &mut [u8],
) -> Result<(Reply, usize, usize), i32> {
    // (never given up for a signal: `pidd` never waits for a client, and a call given up would leave it untold)
    let (len, n) =
        crate::rpc::call_whole(ch, &req.to_bytes(), send, rep, got, u64::MAX).map_err(|e| {
            // (closing is right whether the handles went or not: a value that went names nothing)
            for &h in send {
                sys::handle_close(h);
            }
            e.status()
        })?;
    let close = || {
        for &h in &got[..n] {
            sys::handle_close(h);
        }
    };
    match Reply::decode(&rep[..len]) {
        Some(r) if r.status == 0 => Ok((r, n, len.saturating_sub(pid::REPLY_BYTES))),
        Some(r) => {
            close();
            Err(r.status)
        }
        None => {
            close();
            Err(Status::InvalidArgs.code())
        }
    }
}

fn plain(ch: u64, req: &Request, send: &[u64]) -> Result<Reply, i32> {
    let mut rep = [0u8; pid::REPLY_BYTES];
    call(ch, req, send, &mut [], &mut rep).map(|(r, ..)| r)
}

/// A new channel: `(ours, the server's)`.
fn pair() -> Result<(u64, u64), i32> {
    let c = sys::channel_create();
    if c.status != 0 {
        return Err(c.status);
    }
    Ok((c.a1 as u64, c.a2 as u64))
}

/// A reservation: the PID, the new process's own connection and the one-use bind token. What has not been taken (set to 0) is closed when it is
/// dropped: a token closed unused ends the reservation.
pub struct Reservation {
    pub pid: u32,
    pub conn: u64,
    pub token: u64,
}

impl Reservation {
    /// The connection, which is now the caller's to give to the child.
    pub fn take_conn(&mut self) -> u64 {
        core::mem::take(&mut self.conn)
    }

    /// The token, which is now the caller's to give to whoever binds.
    pub fn take_token(&mut self) -> u64 {
        core::mem::take(&mut self.token)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        for h in [self.conn, self.token] {
            if h != 0 {
                sys::handle_close(h);
            }
        }
    }
}

/// `RESERVE(flags)` on the parent's connection (the channels are made here, so that they are the caller's to pay for).
pub fn reserve(ch: u64, flags: u16) -> Result<Reservation, i32> {
    reserve_with(ch, flags, 0)
}

/// [`reserve`] of a child that starts a chain (D39) numbered `chain`: this connection is written [`Push::ChainEnded`] when no process
/// of it lives. The caller must be in no chain itself.
pub fn reserve_chain(ch: u64, flags: u16, chain: u64) -> Result<Reservation, i32> {
    reserve_with(ch, flags | pid::reserve::CHAIN, chain)
}

fn reserve_with(ch: u64, flags: u16, chain: u64) -> Result<Reservation, i32> {
    let (conn, conn_server) = pair()?;
    let (token, token_server) = match pair() {
        Ok(p) => p,
        Err(e) => {
            sys::handle_close(conn);
            sys::handle_close(conn_server);
            return Err(e);
        }
    };
    let mut made = Reservation {
        pid: 0,
        conn,
        token,
    };
    let req = Request {
        flags,
        x: [chain, 0, 0],
        ..Request::new(op::RESERVE)
    };
    made.pid = plain(ch, &req, &[conn_server, token_server])?.a;
    Ok(made)
}

/// The registration a spawn request to a shell carries (`proto::spawn::FLAG_PID`): a child of this program, which `process` (its
/// `Role::Process` connection) makes, reaped by the server itself (the requester does not wait for it through the server). `None` when
/// there is no process server (no connection), and then the request carries none.
pub fn register(process: Option<u64>) -> Result<Option<Reservation>, i32> {
    process
        .map(|ch| reserve(ch, pid::reserve::AUTOREAP))
        .transpose()
}

/// The strings `/proc` shows of a process: a VMO of the block (each string a `u32` length and its bytes).
#[derive(Debug, Clone, Copy)]
pub struct Strings {
    /// Given away by [`bind`].
    pub vmo: u64,
    pub argc: u32,
    pub envc: u32,
    pub len: u64,
}

/// `BIND`: `proc` (which stays the caller's) is the process of the reservation whose token is `token`. The token and the strings' VMO are consumed
/// whatever comes of it. The PID.
pub fn bind(ch: u64, token: u64, proc: u64, strings: Option<Strings>) -> Result<u32, i32> {
    let d = sys::handle_duplicate(proc, bound_rights());
    if d.status != 0 {
        sys::handle_close(token);
        if let Some(s) = strings {
            sys::handle_close(s.vmo);
        }
        return Err(d.status);
    }
    let mut req = Request::new(op::BIND);
    let mut send = [token, d.a1 as u64, 0];
    let mut n = 2;
    if let Some(s) = strings {
        req.a = s.argc;
        req.b = s.envc;
        req.x[0] = s.len;
        send[2] = s.vmo;
        n = 3;
    }
    plain(ch, &req, &send[..n]).map(|r| r.a)
}

/// [`hello`] that also asks to be written no events of children (a program that waits on their handles).
pub fn hello_no_events(ch: u64) -> Result<Hello, i32> {
    let req = Request {
        flags: pid::hello::NO_EVENTS,
        ..Request::new(op::HELLO)
    };
    greet(ch, &req)
}

/// Who this connection is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Hello {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub sid: u32,
    pub depth: u32,
}

pub fn hello(ch: u64) -> Result<Hello, i32> {
    greet(ch, &Request::new(op::HELLO))
}

/// [`hello`] that also tells what this process catches, ignores and blocks (as [`sets`]), in the one call.
pub fn hello_with_sets(ch: u64, caught: u64, ignored: u64, blocked: u64) -> Result<Hello, i32> {
    let req = Request {
        flags: pid::hello::SETS,
        x: [caught, ignored, blocked],
        ..Request::new(op::HELLO)
    };
    greet(ch, &req)
}

fn greet(ch: u64, req: &Request) -> Result<Hello, i32> {
    let r = plain(ch, req, &[])?;
    Ok(Hello {
        pid: r.a,
        ppid: r.b,
        pgid: r.x[0],
        sid: r.x[1],
        depth: r.x[2],
    })
}

/// Tell the server what this process catches, ignores and blocks (bit `n - 1` for signal `n`).
pub fn sets(ch: u64, caught: u64, ignored: u64, blocked: u64) -> Result<(), i32> {
    let req = Request {
        x: [caught, ignored, blocked],
        ..Request::new(op::SETS)
    };
    plain(ch, &req, &[]).map(|_| ())
}

/// Signal `sig` (0: only ask) to `pid`: it is applied, and what it came to is answered (`proto::pid::disposition`).
pub fn signal(ch: u64, pid: u32, sig: u32) -> Result<u32, i32> {
    let req = Request {
        a: pid,
        b: sig,
        ..Request::new(op::SIGNAL)
    };
    plain(ch, &req, &[]).map(|r| r.a)
}

/// `kill(to, sig)` as POSIX reads `to` (a PID, 0: the caller's group, -1: everyone in view, -g: group g); the disposition for one PID.
pub fn kill(ch: u64, to: i32, sig: u32) -> Result<u32, i32> {
    signal(ch, to as u32, sig)
}

/// [`signal`] to the process whose koid is `koid`, whatever its number (a `pidfd`).
pub fn signal_koid(ch: u64, sig: u32, koid: u64) -> Result<u32, i32> {
    let req = Request {
        flags: pid::signal::KOID,
        b: sig,
        x: [koid, 0, 0],
        ..Request::new(op::SIGNAL)
    };
    plain(ch, &req, &[]).map(|r| r.a)
}

/// The default action of the stop signal `sig`, for the caller itself, which has taken it and does not catch it.
pub fn stop_myself(ch: u64, sig: u32) -> Result<(), i32> {
    let req = Request {
        flags: pid::signal::DEFAULT,
        b: sig,
        ..Request::new(op::SIGNAL)
    };
    plain(ch, &req, &[]).map(|_| ())
}

// ---- exec (SGN9) ----

/// `EXEC_PREPARE`: the new program's connection, to be its `Role::ProcessExec`. The server keeps this process's signals until
/// [`exec_commit`] or [`exec_abort`]. The handle is the caller's: closing it unused ends the `exec` too.
pub fn exec_prepare(ch: u64) -> Result<u64, i32> {
    connection(ch, &Request::new(op::EXEC_PREPARE))
}

/// `EXEC_COMMIT`: `proc` (given away, with the rights [`bind`] asks for) takes this process's place under its PID, with `strings` for
/// `/proc` (their VMO given away too). `blocked` is the mask it starts with and `pending` the signals taken and not delivered. After
/// `Ok` this process has no PID and no connection: it ends.
pub fn exec_commit(
    ch: u64,
    proc: u64,
    blocked: u64,
    pending: u64,
    strings: Option<Strings>,
) -> Result<(), i32> {
    let mut req = Request {
        x: [blocked, pending, 0],
        ..Request::new(op::EXEC_COMMIT)
    };
    let mut send = [proc, 0];
    let mut n = 1;
    if let Some(s) = strings {
        req.flags = pid::exec::STRINGS;
        req.a = s.argc;
        req.b = s.envc;
        req.x[2] = s.len;
        send[1] = s.vmo;
        n = 2;
    }
    plain(ch, &req, &send[..n]).map(|_| ())
}

/// The `exec` is given up: what was kept is this process's again.
pub fn exec_abort(ch: u64) -> Result<(), i32> {
    plain(ch, &Request::new(op::EXEC_ABORT), &[]).map(|_| ())
}

/// The PID that is replacing itself, asked by whoever holds the new program's connection `conn` (from [`exec_prepare`]).
pub fn exec_who(ch: u64, conn: u64) -> Result<u32, i32> {
    let ids = sys::koids(conn);
    if ids.status != 0 {
        return Err(ids.status);
    }
    let req = Request {
        x: [ids.a2 as u64, 0, 0],
        ..Request::new(op::EXEC_WHO)
    };
    plain(ch, &req, &[]).map(|r| r.a)
}

pub fn setpgid(ch: u64, pid_of: u32, pgid: u32) -> Result<(), i32> {
    let req = Request {
        a: pid_of,
        b: pgid,
        ..Request::new(op::SETPGID)
    };
    plain(ch, &req, &[]).map(|_| ())
}

/// The new session's number.
pub fn setsid(ch: u64) -> Result<u32, i32> {
    plain(ch, &Request::new(op::SETSID), &[]).map(|r| r.a)
}

/// The controlling terminal of the session `leader` leads (`TIOCSCTTY`, SGN10): the end of a channel whose signals `pidd` turns into
/// signals to the terminal's foreground group (`proto::pid::ttysig`). The end can do nothing but set them: it is what `consoled` gets.
pub fn terminal(ch: u64, leader: u32) -> Result<u64, i32> {
    let (ours, theirs) = pair()?;
    let req = Request {
        a: leader,
        ..Request::new(op::TERMINAL)
    };
    if let Err(e) = plain(ch, &req, &[theirs]) {
        sys::handle_close(ours);
        return Err(e);
    }
    let d = sys::handle_duplicate(
        ours,
        Rights::SIGNAL_PEER.0 | Rights::WAIT.0 | Rights::TRANSFER.0,
    );
    sys::handle_close(ours);
    if d.status != 0 {
        return Err(d.status);
    }
    Ok(d.a1 as u64)
}

/// Make group `pgid` the foreground group of the caller's terminal. `BACKGROUND`: SIGTTOU was sent to the caller's group and nothing changed.
pub fn tcsetpgrp(ch: u64, pgid: u32, blocks_ttou: bool) -> Result<(), i32> {
    let req = Request {
        a: pgid,
        flags: if blocks_ttou {
            pid::tcset::BLOCKS_TTOU
        } else {
            0
        },
        ..Request::new(op::TCSETPGRP)
    };
    plain(ch, &req, &[]).map(|_| ())
}

/// The page of the caller's terminal ([`pid::ttypage`]): a VMO to map and read (SGN11).
pub fn ttypage(ch: u64) -> Result<u64, i32> {
    let mut got = [0u64; 1];
    let mut rep = [0u8; pid::REPLY_BYTES];
    let (_, n, _) = call(ch, &Request::new(op::TTYPAGE), &[], &mut got, &mut rep)?;
    if n != 1 {
        return Err(Status::InvalidArgs.code());
    }
    Ok(got[0])
}

/// May the caller read (or `write`) its terminal? `BACKGROUND`: SIGTTIN (SIGTTOU) was sent to the caller's group; ask again once it goes on.
pub fn ttycheck(ch: u64, write: bool, blocks: bool) -> Result<(), i32> {
    let req = Request {
        flags: if write { pid::ttycheck::WRITE } else { 0 }
            | if blocks { pid::ttycheck::BLOCKS } else { 0 },
        ..Request::new(op::TTYCHECK)
    };
    plain(ch, &req, &[]).map(|_| ())
}

/// Set the terminal's `TOSTOP` flag.
pub fn tostop(ch: u64, on: bool) -> Result<(), i32> {
    let req = Request {
        a: u32::from(on),
        ..Request::new(op::TTYSET)
    };
    plain(ch, &req, &[]).map(|_| ())
}

/// The foreground group of the caller's terminal.
pub fn tcgetpgrp(ch: u64) -> Result<u32, i32> {
    plain(ch, &Request::new(op::TCGETPGRP), &[]).map(|r| r.a)
}

/// `(group, session)` of `pid_of` (0: the caller).
pub fn getpg(ch: u64, pid_of: u32) -> Result<(u32, u32), i32> {
    let req = Request {
        a: pid_of,
        ..Request::new(op::GETPG)
    };
    plain(ch, &req, &[]).map(|r| (r.x[0], r.x[1]))
}

/// A process handle (INSPECT, WAIT) on a process in view.
pub fn pidfd(ch: u64, pid_of: u32) -> Result<u64, i32> {
    pidfd_named(ch, pid_of).map(|(h, _)| h)
}

/// [`pidfd`] with the PID's koid: the first process's, which names the PID whatever `exec`s it makes ([`signal_koid`]).
pub fn pidfd_named(ch: u64, pid_of: u32) -> Result<(u64, u64), i32> {
    let req = Request {
        a: pid_of,
        ..Request::new(op::PIDFD)
    };
    let mut rep = [0u8; pid::REPLY_BYTES];
    let mut got = [0u64; 1];
    let (r, n, _) = call(ch, &req, &[], &mut got, &mut rep)?;
    if n == 1 {
        Ok((got[0], u64::from(r.x[0]) | u64::from(r.x[1]) << 32))
    } else {
        Err(Status::InvalidArgs.code())
    }
}

/// A one-use ticket that says who asked for it, to whoever receives it at the end whose koid is `at`: what [`who`] takes.
pub fn ticket(ch: u64, at: u64) -> Result<u64, i32> {
    let req = Request {
        x: [at, 0, 0],
        ..Request::new(op::TICKET)
    };
    connection(ch, &req)
}

/// The PID that asked for `ticket` (consumed), which arrived at the end whose koid is `at`.
pub fn who(ch: u64, ticket: u64, at: u64) -> Result<u32, i32> {
    let req = Request {
        x: [at, 0, 0],
        ..Request::new(op::WHO)
    };
    plain(ch, &req, &[ticket]).map(|r| r.a)
}

/// The caller listens on the channel end `rx` ([`pid::op::LISTEN`]): the end to keep while it does.
pub fn listen(ch: u64, rx: u64) -> Result<u64, i32> {
    let d = sys::handle_duplicate(rx, Rights::SAME.0);
    if d.status != 0 {
        return Err(d.status);
    }
    let held = d.a1 as u64;
    let (ours, theirs) = match pair() {
        Ok(p) => p,
        Err(e) => {
            sys::handle_close(held);
            return Err(e);
        }
    };
    match plain(ch, &Request::new(op::LISTEN), &[held, theirs]) {
        Ok(_) => Ok(ours),
        Err(e) => {
            sys::handle_close(ours);
            Err(e)
        }
    }
}

/// The PID that listens on the channel end of koid `koid`.
pub fn listener(ch: u64, koid: u64) -> Result<u32, i32> {
    let req = Request {
        x: [koid, 0, 0],
        ..Request::new(op::LISTENER)
    };
    plain(ch, &req, &[]).map(|r| r.a)
}

/// Written and not answered; a write that is refused is made as a call, which is answered. False: neither was taken, and the caller
/// keeps what it had to say.
fn oneway(ch: u64, req: &Request) -> bool {
    let b = req.to_bytes();
    sys::channel_write(ch, b.as_ptr(), b.len(), core::ptr::null(), 0).status == 0
        || plain(ch, req, &[]).is_ok()
}

/// `sigqueue` (`code`: `SI_QUEUE`, or `SI_USER` for `kill`) of the real-time signal `sig` to `pid`, with `value`. The first of a
/// signal to a target is sent with a stash, which is made here so that it, and every record queued in it, is memory of this program's
/// job. An error is `pidd`'s status (`LIMIT`: this program cannot pay for one more) or a kernel status.
pub fn queue(ch: u64, pid_of: u32, sig: u32, code: i32, value: u64) -> Result<u32, i32> {
    let mut req = Request {
        a: pid_of,
        b: sig,
        x: [value, u64::from(code as u32), 0],
        ..Request::new(op::QUEUE)
    };
    match plain(ch, &req, &[]) {
        Ok(r) => Ok(r.a),
        Err(pid::status::NEED_STASH) => {
            let (tx, rx) = pair()?;
            req.flags = pid::queue::STASH;
            plain(ch, &req, &[tx, rx]).map(|r| r.a)
        }
        Err(e) => Err(e),
    }
}

/// The signals of `mask` are taken (recorded as pending here): written and not answered.
pub fn ack(ch: u64, mask: u64) -> bool {
    oneway(
        ch,
        &Request {
            x: [mask, 0, 0],
            ..Request::new(op::ACK)
        },
    )
}

/// [`ack`] that is written or not at all (never a call): false if refused for memory or quota.
pub fn try_ack(ch: u64, mask: u64) -> bool {
    let b = Request {
        x: [mask, 0, 0],
        ..Request::new(op::ACK)
    }
    .to_bytes();
    sys::channel_write(ch, b.as_ptr(), b.len(), core::ptr::null(), 0).status == 0
}

/// [`ack`] as a call: answered once the server has done with it and what was written before, and has written what that let it.
pub fn sync(ch: u64, mask: u64) -> bool {
    let req = Request {
        x: [mask, 0, 0],
        ..Request::new(op::ACK)
    };
    plain(ch, &req, &[]).is_ok()
}

/// The batch of `sig` written here is given back, `taken` records of it used ([`op::RETURN`]): written and not answered.
pub fn give_back(ch: u64, sig: u32, taken: u32) -> bool {
    oneway(
        ch,
        &Request {
            x: [u64::from(sig), u64::from(taken), 0],
            ..Request::new(op::RETURN)
        },
    )
}

/// What the server wrote unasked (`proto::pid::push`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// (the records go by value: who reads the connection may be the signal thread, which allocates nothing)
#[allow(clippy::large_enum_variant)]
pub enum Push {
    /// A signal and what `siginfo` says of it: the sender's PID (0: none), `si_code` and the value.
    Signal {
        sig: u32,
        sender: u32,
        code: i32,
        value: u64,
    },
    /// Queued real-time signals of one sender, oldest first: the first `n` of `records`. They are the server's until `ACK` of the
    /// signal's bit.
    Queued {
        sig: u32,
        sender: u32,
        n: u32,
        records: Records,
        /// More of the signal are queued behind these.
        more: bool,
    },
    Ppid(u32),
    Pgrp(u32),
    Exited {
        child: u32,
        code: i32,
        released: bool,
        /// Of its process (0: it never ran).
        koid: u64,
    },
    Stopped {
        child: u32,
        sig: u32,
        /// The number of this stop or going on (`proto::pid`).
        turn: u32,
    },
    Continued {
        child: u32,
        turn: u32,
    },
    /// No process of the chain this connection started ([`reserve_chain`]) lives (D39).
    ChainEnded {
        chain: u64,
    },
    Gone {
        child: u32,
    },
    Moved {
        child: u32,
        pgrp: u32,
    },
}

/// One queued signal: `si_code` and the value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Record {
    pub code: i32,
    pub value: u64,
}

/// The records of one message.
pub type Records = [Record; pid::BATCH_BYTES / pid::RECORD_BYTES];

/// The next thing the server wrote to the connection `ch`, if there is one. Never blocks.
pub fn pushed(ch: u64) -> Option<Push> {
    loop {
        let mut b = [0u8; pid::MAX_REPLY_BYTES];
        let r = sys::channel_read(ch, b.as_mut_ptr(), b.len(), core::ptr::null_mut(), 0);
        if r.status != 0 {
            return None;
        }
        let len = r.a1.min(b.len());
        let Some(m) = Reply::decode(&b[..len]) else {
            continue;
        };
        let records = &b[pid::REPLY_BYTES.min(len)..len];
        if let Some(p) = push_of(m.status, m.a, m.b, m.x[0] != 0, [m.x[1], m.x[2]], records) {
            return Some(p);
        }
    }
}

/// The push of `kind` with the words `a`, `b`, `released` and `koid` (a value, or a count, in other kinds) and the records after them.
fn push_of(
    kind: i32,
    a: u32,
    b: u32,
    released: bool,
    koid: [u32; 2],
    after: &[u8],
) -> Option<Push> {
    use pid::push as p;
    Some(match kind {
        p::SIGNAL => Push::Signal {
            sig: a & 0xff,
            sender: b,
            code: i32::from((a >> 8) as u8 as i8),
            value: u64::from(koid[0]) | u64::from(koid[1]) << 32,
        },
        p::QUEUED => {
            let mut records = Records::default();
            let mut n = 0;
            for (out, c) in records
                .iter_mut()
                .zip(after.as_chunks::<{ pid::RECORD_BYTES }>().0)
            {
                out.code = i32::from_le_bytes([c[0], c[1], c[2], c[3]]);
                out.value =
                    u64::from_le_bytes([c[8], c[9], c[10], c[11], c[12], c[13], c[14], c[15]]);
                n += 1;
            }
            Push::Queued {
                sig: a,
                sender: b,
                n,
                records,
                more: released,
            }
        }
        p::PPID => Push::Ppid(a),
        p::PGRP => Push::Pgrp(a),
        p::EXITED => Push::Exited {
            child: a,
            code: b as i32,
            released,
            koid: u64::from(koid[0]) | u64::from(koid[1]) << 32,
        },
        p::STOPPED => Push::Stopped {
            child: a,
            sig: b,
            turn: koid[0],
        },
        p::CONTINUED => Push::Continued {
            child: a,
            turn: koid[0],
        },
        p::GONE => Push::Gone { child: a },
        p::CHAIN_ENDED => Push::ChainEnded {
            chain: u64::from(koid[0]) | u64::from(koid[1]) << 32,
        },
        p::MOVED => Push::Moved { child: a, pgrp: b },
        _ => return None,
    })
}

/// Ask for what the server holds (it raised [`pid::ASK`] on `ch`); `have` is how many this connection has had this way. The next
/// message and the new count, `None` when there is nothing more. An error is a refusal of the call, with nothing lost: the next ask
/// is given what this one was to have had.
pub fn fetch(ch: u64, have: u32) -> Result<Option<(Push, u32)>, i32> {
    let mut rep = [0u8; pid::MAX_REPLY_BYTES];
    let req = Request {
        x: [u64::from(have), 0, 0],
        ..Request::new(op::FETCH)
    };
    let (r, _, after) = call(ch, &req, &[], &mut [], &mut rep)?;
    let after = &rep[pid::REPLY_BYTES..pid::REPLY_BYTES + after];
    let push = push_of(
        (r.a & !(1 << 31)) as i32,
        r.b,
        r.x[0],
        r.a >> 31 != 0,
        [r.x[1], r.x[2]],
        after,
    );
    Ok(push.map(|p| (p, r.x[3])))
}

/// What the reader of a connection keeps of its asking ([`take`]).
pub struct Asked {
    /// The messages had by [`fetch`].
    have: AtomicU32,
    /// An ask was refused: it is made again at the reader's next look, whether or not the bit is up.
    refused: AtomicBool,
}

impl Asked {
    pub const fn new() -> Asked {
        Asked {
            have: AtomicU32::new(0),
            refused: AtomicBool::new(false),
        }
    }

    /// Whether an ask that was refused has not been made good: the server still holds something.
    pub fn refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst)
    }

    /// As after an ask that was refused, though none was (a test's hook).
    pub fn pretend_refused(&self) {
        self.refused.store(true, Ordering::SeqCst);
    }

    /// For a connection of its own (a `fork` child's).
    pub fn reset(&self) {
        self.have.store(0, Ordering::SeqCst);
        self.refused.store(false, Ordering::SeqCst);
    }
}

impl Default for Asked {
    fn default() -> Asked {
        Asked::new()
    }
}

/// Everything the server has for the connection `ch` (one reader at a time): what it wrote, and, if it says it could not write ([`pid::ASK`],
/// or an ask of ours was refused), what it holds. The bit is cleared **before** the asking: what is owed after the last answer raises it
/// again. Never waits for anything but the server's answers. An error: the ask was refused for room, and nothing is lost.
pub fn take(ch: u64, asked: &Asked, f: &mut dyn FnMut(Push)) -> Result<(), i32> {
    loop {
        // (one call says both, and nothing more is made when there is nothing: a look costs what a read of the empty queue did. What was
        // written before the server raised the bit is in a look that sees the bit)
        let up = sys::object_signals(ch);
        let up = if up.status == 0 { up.a1 as u32 } else { 0 };
        // (what was written first: the server writes nothing while it holds something)
        if up & signals::READABLE != 0 {
            while let Some(p) = pushed(ch) {
                f(p);
            }
        }
        if !asked.refused.load(Ordering::SeqCst) && up & pid::ASK == 0 {
            return Ok(());
        }
        sys::object_signal(ch, pid::ASK, 0);
        loop {
            match fetch(ch, asked.have.load(Ordering::SeqCst)) {
                Ok(Some((p, have))) => {
                    asked.have.store(have, Ordering::SeqCst);
                    // (what is in the queue was written before the server held this: an earlier bit may have had us ask before reading it)
                    while let Some(q) = pushed(ch) {
                        f(q);
                    }
                    f(p);
                }
                Ok(None) => {
                    asked.refused.store(false, Ordering::SeqCst);
                    break;
                }
                Err(e) => {
                    let room = [Status::NoMemory, Status::Quota, Status::ShouldWait]
                        .iter()
                        .any(|s| s.code() == e);
                    asked.refused.store(room, Ordering::SeqCst);
                    return if room { Err(e) } else { Ok(()) };
                }
            }
        }
    }
}

/// The child `pid` of process koid `koid` (0: not known) has been waited for: written and not answered. A child of that number that is
/// another process is left.
pub fn reap(ch: u64, pid: u32, koid: u64) -> bool {
    oneway(
        ch,
        &Request {
            a: pid,
            x: [koid, 0, 0],
            ..Request::new(op::REAP)
        },
    )
}

/// The stop or going on `turn` of the child `pid` has been waited for: written and not answered, as [`reap`].
pub fn took(ch: u64, pid: u32, turn: u32) -> bool {
    oneway(
        ch,
        &Request {
            flags: pid::reap::TOOK,
            a: pid,
            x: [0, u64::from(turn), 0],
            ..Request::new(op::REAP)
        },
    )
}

/// The caller's children from `cursor` (0: the first), each given to `f`; the cursor to go on from (0: done).
pub fn children(ch: u64, cursor: u32, f: &mut dyn FnMut(pid::child::Record)) -> Result<u32, i32> {
    let mut rep = [0u8; pid::MAX_REPLY_BYTES];
    let req = Request {
        a: cursor,
        ..Request::new(op::CHILDREN)
    };
    let (r, _, len) = call(ch, &req, &[], &mut [], &mut rep)?;
    let payload = &rep[pid::REPLY_BYTES..pid::REPLY_BYTES + len];
    for b in payload
        .as_chunks::<{ pid::child::BYTES }>()
        .0
        .iter()
        .take(r.a as usize)
    {
        if let Some(c) = pid::child::Record::decode(b) {
            f(c);
        }
    }
    Ok(r.x[0])
}

/// The child the reserved number `pid` stands for ended with `code` and was never a process.
pub fn ended(ch: u64, pid: u32, code: i32) -> Result<(), i32> {
    let req = Request {
        a: pid,
        b: code as u32,
        ..Request::new(op::ENDED)
    };
    plain(ch, &req, &[]).map(drop)
}

fn connection(ch: u64, req: &Request) -> Result<u64, i32> {
    let (ours, theirs) = pair()?;
    match plain(ch, req, &[theirs]) {
        Ok(_) => Ok(ours),
        Err(e) => {
            sys::handle_close(ours);
            Err(e)
        }
    }
}

/// A connection that may only `BIND` (a launcher's).
pub fn binder(ch: u64) -> Result<u64, i32> {
    connection(ch, &Request::new(op::BINDER))
}

/// A connection that may only look, with the view of the scope of `pid` (`procd`'s).
pub fn viewer(ch: u64, pid: u32) -> Result<u64, i32> {
    connection(
        ch,
        &Request {
            a: pid,
            ..Request::new(op::VIEWER)
        },
    )
}

/// The PIDs above `after` that the view sees (`scope`: 0 the connection's, else one nested in it), at most [`pid::PAGE_PIDS`]: how many, and
/// where to go on (0: there are no more).
pub fn page(
    ch: u64,
    scope: u64,
    after: u32,
    out: &mut [u32; pid::PAGE_PIDS],
) -> Result<(usize, u32), i32> {
    let req = Request {
        b: after,
        x: [scope, 0, 0],
        ..Request::new(op::PAGE)
    };
    let mut rep = [0u8; pid::MAX_REPLY_BYTES];
    let (r, _, payload) = call(ch, &req, &[], &mut [], &mut rep)?;
    let n = (r.a as usize).min(payload / 4).min(out.len());
    for (i, p) in out.iter_mut().take(n).enumerate() {
        let at = pid::REPLY_BYTES + 4 * i;
        *p = u32::from_le_bytes([rep[at], rep[at + 1], rep[at + 2], rep[at + 3]]);
    }
    Ok((n, r.x[0]))
}

/// `(running, known, the last PID)` of what the view sees.
pub fn summary(ch: u64, scope: u64) -> Result<(u32, u32, u32), i32> {
    let req = Request {
        x: [scope, 0, 0],
        ..Request::new(op::SUMMARY)
    };
    plain(ch, &req, &[]).map(|r| (r.a, r.b, r.x[0]))
}

/// The scope of `pid`, if the view sees it.
pub fn scope_of(ch: u64, scope: u64, pid_of: u32) -> Result<u64, i32> {
    let req = Request {
        b: pid_of,
        x: [scope, 0, 0],
        ..Request::new(op::SCOPE)
    };
    plain(ch, &req, &[]).map(|r| u64::from(r.x[0]) | u64::from(r.x[1]) << 32)
}

/// A process as `INFO` shows it. `proc` and `strings` (0: none) are closed when it is dropped.
#[derive(Debug, PartialEq, Eq)]
pub struct Info {
    /// `proto::pid::state`.
    pub state: u32,
    pub code: i32,
    pub ppid: u32,
    pub argc: u32,
    pub envc: u32,
    pub len: u32,
    pub proc: u64,
    pub strings: u64,
}

impl Drop for Info {
    fn drop(&mut self) {
        for h in [self.proc, self.strings] {
            if h != 0 {
                sys::handle_close(h);
            }
        }
    }
}

/// `pid` as the view sees it: `NO_PROCESS` out of it.
pub fn info(ch: u64, scope: u64, pid_of: u32) -> Result<Info, i32> {
    let req = Request {
        x: [scope, 0, 0],
        b: pid_of,
        ..Request::new(op::INFO)
    };
    let mut rep = [0u8; pid::REPLY_BYTES];
    let mut got = [0u64; 2];
    let (r, n, _) = call(ch, &req, &[], &mut got, &mut rep)?;
    Ok(Info {
        state: r.a,
        code: r.b as i32,
        ppid: r.x[0],
        argc: r.x[1],
        envc: r.x[2],
        len: r.x[3],
        proc: if n > 0 { got[0] } else { 0 },
        strings: if n > 1 { got[1] } else { 0 },
    })
}

/// Tell `procd` that the `/proc` connection `proc_ns` is `pid`'s (`proto::file::op::TAG`): written and not answered, so that a connection that
/// is not `procd`'s can hold nobody; it is ahead of every request the program will send on it.
pub fn tag(proc_ns: u64, pid_of: u32) -> i32 {
    let req = proto::file::Request {
        txid: 0,
        op: proto::file::op::TAG,
        flags: 0,
        rights: 0,
        a: u64::from(pid_of),
        b: 0,
        payload: &[],
    };
    match req.encode() {
        Ok(b) => sys::channel_write(proc_ns, b.as_ptr(), b.len(), core::ptr::null(), 0).status,
        Err(_) => Status::NoMemory.code(),
    }
}

/// What a new process is bound through before it starts (the loader calls [`Gate::pass`]): the process server connection to `BIND` on, the
/// token, what `/proc` shows of it and its `/proc` connection (0: none). The token and the strings are the gate's and go with it.
pub struct Gate {
    pidd: u64,
    token: u64,
    strings: Option<Strings>,
    proc_ns: u64,
    /// The PID, once bound.
    pub pid: u32,
}

impl Gate {
    pub fn new(pidd: u64, token: u64, strings: Option<Strings>, proc_ns: u64) -> Gate {
        Gate {
            pidd,
            token,
            strings,
            proc_ns,
            pid: 0,
        }
    }

    /// Bind `proc` (not yet started): 0, or the kernel status that refuses the start.
    pub fn pass(&mut self, proc: u64) -> i32 {
        let token = core::mem::take(&mut self.token);
        if token == 0 || self.pidd == 0 {
            if token != 0 {
                sys::handle_close(token);
            }
            return Status::AccessDenied.code();
        }
        match bind(self.pidd, token, proc, self.strings.take()) {
            Ok(p) => {
                self.pid = p;
                // (a tag that is not sent would leave the program the wider view of whoever's connection it was cloned from)
                if self.proc_ns != 0 {
                    return tag(self.proc_ns, p);
                }
                0
            }
            Err(e) => kernel_status(e),
        }
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        if self.token != 0 {
            sys::handle_close(self.token);
        }
        if let Some(s) = self.strings {
            sys::handle_close(s.vmo);
        }
    }
}

/// Start the process server from `image` in `job`: its process and the root connection, which is init's (PID 1). A refusal leaves nothing.
pub fn start_server(image: crate::spawn::ImageRef, job: u64) -> Result<(u64, u64), i32> {
    use proto::startup::{Role, Startup};
    let no_memory = Status::NoMemory.code();
    let st =
        Startup::with(&[b"pidd"], &[], &[], &[(Role::ServicePid, 0)]).map_err(|_| no_memory)?;
    let bytes = st.encode_inline().map_err(|_| no_memory)?;
    let (ours, theirs) = pair()?;
    match image.spawn_in(&bytes, &[theirs], job) {
        Ok(p) => Ok((p, ours)),
        Err(e) => {
            sys::handle_close(ours);
            Err(match e {
                crate::spawn::SpawnError::Sys(s) => s,
                _ => Status::InvalidArgs.code(),
            })
        }
    }
}

/// The strings of a service that is shown by its name alone, in a VMO charged to `job`.
pub fn name_strings(name: &[u8], job: u64) -> Option<Strings> {
    let len = 4 + name.len() as u64;
    let v = sys::vmo_create_bytes(len, job, 0);
    if v.status != 0 {
        return None;
    }
    let vmo = v.a1 as u64;
    let n = (name.len() as u32).to_le_bytes();
    if sys::vmo_write(vmo, 0, n.as_ptr(), 4).status != 0
        || sys::vmo_write(vmo, 4, name.as_ptr(), name.len()).status != 0
    {
        sys::handle_close(vmo);
        return None;
    }
    Some(Strings {
        vmo,
        argc: 1,
        envc: 0,
        len,
    })
}
