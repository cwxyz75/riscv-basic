//! The process server's protocol (SGN6): what a process, a launcher and `procd` ask `pidd`.
//!
//! **The server knows its caller by the connection the request came on.** No message carries a PID as proof: a PID in a request names a
//! target, and the answer is as the caller's connection may see it. A request is a `channel_call` of [`REQUEST_BYTES`] bytes (`REAP` and
//! `ACK` are written and not answered). **The client makes the channels** a reservation and a viewer need and gives the server its ends,
//! so that the kernel objects are charged to the client.
//!
//! Request: `txid:u32, op:u16, flags:u16, a:u32, b:u32, x:u64 * 3`. Reply: `txid:u32, status:i32, a:u32, b:u32, x:u32 * 4`, then for
//! `PAGE` `a` PIDs, each a `u32`. A refusal for memory or quota may be 8 bytes, the status a kernel status (negative).
//!
//! | op | from | handles | `flags`, `a`, `b`, `x` | reply |
//! |---|---|---|---|---|
//! | `RESERVE` | a process | the server's ends of the child's connection and of the bind token | `flags`; with [`reserve::CHAIN`], `x[0]`: the chain's number | `a`: PID |
//! | `BIND` | a process or a binder | the token, a process handle with KILL, then the strings' VMO if `x[0] > 0` | `a`: argc, `b`: envc, `x[0]`: the strings' bytes | `a`: PID |
//! | `HELLO` | a process | | `flags`; with [`hello::SETS`], `x`: caught, ignored, blocked (as `SETS`, before the answer) | `a`: PID, `b`: parent; `x`: group, session, depth |
//! | `SETS` | a process | | `x`: caught, ignored, blocked | |
//! | `SIGNAL` | a process | | `a`: the target as `kill` takes it (a PID, 0: the caller's group, -1: everyone in view but the caller, -g: group g), `b`: signal (0: ask only); with [`signal::KOID`], `x[0]`: the process's koid, and `a` is not read | `a`: [`disposition`] (one PID's) |
//! | `REAP` | a process | | `a`: PID, `x[0]`: its process's koid (0: any); with [`reap::TOOK`], `x[1]`: the number of the stop or going on waited for, and nothing is reaped | none |
//! | `CHILDREN` | a process | | `a`: from this child (0: the first) | `a`: how many [`child`] records follow (at most [`child::PER_REPLY`]), `x[0]`: go on from this one (0: done) |
//! | `ENDED` | a process | | `a`: a PID the caller reserved, `b`: the exit code of the child it stands for, which was never a process | |
//! | `BINDER` | a process | the server's end of a binder's connection | | |
//! | `VIEWER` | a process | the server's end of a viewer's connection | `a`: the PID whose scope it sees | |
//! | `PAGE` | a viewer or a process | | `b`: after this PID, `x[0]`: as scope | `a`: how many; `x[0]`: go on after this (0: done) |
//! | `SUMMARY` | a viewer or a process | | `x[0]`: as scope | `a`: running, `b`: known, `x[0]`: the last PID |
//! | `INFO` | a viewer or a process | | `b`: PID, `x[0]`: as scope | `a`: [`state`], `b`: exit code; `x`: parent, argc, envc, strings' bytes; handles (a viewer's alone): the process (INSPECT), then the strings' VMO if it has strings |
//! | `SCOPE` | a viewer or a process | | `b`: PID, `x[0]`: as scope | `x[0]`, `x[1]`: the PID's scope, low and high |
//! | `SETPGID` | a process | | `a`: PID (0: the caller), `b`: group (0: the PID's own) | |
//! | `SETSID` | a process | | | `a`: the session |
//! | `GETPG` | a process | | `a`: PID (0: the caller) | `x`: group, session |
//! | `ACK` | a process | | `x[0]`: the signals taken; asked as a call it is answered after what it let through is written | none |
//! | `PIDFD` | a process | | `a`: PID | handle: the process (INSPECT, WAIT, TRANSFER, DUPLICATE); `x[0]`, `x[1]`: the PID's koid, low and high (below) |
//! | `TICKET` | a process | the server's end of a ticket | `x[0]`: the koid of the end the ticket is to arrive at | |
//! | `WHO` | a process | the ticket | `x[0]`: the koid of the end it arrived at | `a`: the PID that asked for it, if it was for that end, it still lives and the caller's view holds it |
//! | `TERMINAL` | a root-scope process (`sessiond`) | the server's end of the terminal's channel ([`ttysig`]) | `a`: the PID of a session leader: its session gets the terminal (`TIOCSCTTY`), its group the foreground | |
//! | `TCSETPGRP` | a process | | `a`: a group of the caller's session: it is the terminal's foreground group; flags [`tcset`] | |
//! | `TCGETPGRP` | a process | | | `a`: the foreground group (0: not in view) |
//! | `TTYPAGE` | a process | | | the reply's handle: the terminal's page ([`ttypage`]), to map and read |
//! | `TTYCHECK` | a process | | flags [`ttycheck`] | status [`status::BACKGROUND`]: SIGTTIN or SIGTTOU was sent to the caller's group |
//! | `TTYSET` | a process | | `a`: `TOSTOP`, 0 or 1 | |
//! | `EXEC_PREPARE` | a process | the server's end of the new program's connection | | |
//! | `EXEC_COMMIT` | a process | the new process (with `BIND`'s rights), then its strings' VMO with [`exec::STRINGS`] | `flags`; `a`: argc, `b`: envc, `x[0]`: the new program's blocked set, `x[1]`: the signals the caller had taken and not delivered, `x[2]`: the strings' bytes | |
//! | `EXEC_ABORT` | a process | | | |
//! | `EXEC_WHO` | a process | | `x[0]`: the koid of the server's end of a connection `EXEC_PREPARE` gave | `a`: the PID that is replacing itself, if the caller's view holds it |
//!
//! **`exec`.** Between `EXEC_PREPARE` and the end of the exec the server keeps what is sent to the caller and writes nothing to a
//! connection of it, but for what ends or stops the process. The new program's `HELLO` on the connection of `EXEC_PREPARE` is held until
//! `EXEC_COMMIT`, and that connection serves nothing else before. `EXEC_COMMIT` puts the new process under the PID: the caller's
//! connection is closed after the reply, caught signals are at their default, and the new program is answered. A caller that ends first,
//! an `EXEC_ABORT`, or a commit that is refused and followed by one, closes the new connection: its `HELLO` fails and it ends.
//!
//! **The server is the truth about a PID's children** (SGN9): an `exec`'s new program asks for them (`CHILDREN`) and is told of each as it
//! is now. A reservation it is told of that is then not used is [`push::GONE`]. A stop or a going on has a number, the one after the last
//! (in the push's `x[1]` and the record); what is written with an older number than a process has heard of is stale. One it has waited
//! for it says so ([`reap::TOOK`]), and no later program is told of that one again. A walk may answer a child twice (a `CHILDREN` from a
//! cursor that is gone starts over); it misses none, for those answered are the ones made before the `exec`.
//!
//! **The PID's koid** is the koid of the first process bound to it: it names the PID for as long as the entry lives, whatever `exec`s
//! it makes (`SIGNAL` with [`signal::KOID`]).
//!
//! | `QUEUE` | a process | with [`queue::STASH`], a new stash: the two ends of a channel the caller made | `flags`, `a`: PID, `b`: signal (0 to ask; one below 34 is not queued: the first pending one keeps its value), `x[0]`: the value, `x[1]`: `si_code` (0 `SI_USER`, -1 `SI_QUEUE`) | `a`: [`disposition`]; [`status::NEED_STASH`], [`status::LIMIT`] |
//! | `RETURN` | a process | | `x[0]`: a real-time signal, `x[1]`: how many records of the batch of it written here were taken: the batch is given back (before `EXEC_COMMIT`) | none |
//!
//! **Queued real-time signals** (SGN8). `sigqueue` of a signal the target catches or blocks puts a record in the target's queue. The
//! records of one sender for one target and signal are messages in a **stash**: a channel the sender made, whose two ends it hands to
//! the server with the first one ([`status::NEED_STASH`] says one is wanted), so that the kernel charges each queued record to the
//! sender's job and refuses at its limit ([`status::LIMIT`], EAGAIN). The server writes up to 32 of them in one [`push::QUEUED`], and
//! the next message of that signal once it is acknowledged (`ACK` of the signal's bit), when the records leave the stash and the
//! charge returns.
//!
//! **Chains** (D39). A process that is in no chain may start one with its child ([`reserve::CHAIN`]; one in a chain is refused,
//! `PERMISSION`). The child and everything reserved under it, by `fork`, `posix_spawn` or a request to a shell, are the chain's members,
//! across `exec`, a new group or session and a change of parent. A reservation is a member until it is bound and ends or is given up.
//! When no member lives, the one that started the chain is written [`push::CHAIN_ENDED`] with its number, once (it asks to be told
//! whatever it said of its children's events). A starter that has ended is told nothing.
//!
//! **What the server writes to a process's connection** unasked (the replies to its calls are never in the queue, so whatever is there to
//! read is one of these): a [`Reply`] with `txid` 0 and `status` a [`push`] code. A signal stays pending until the process says `ACK`; if
//! the connection has no room the server writes when it has (WRITABLE): nothing is dropped.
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
    pub const SETPGID: u16 = 13;
    pub const SETSID: u16 = 14;
    pub const GETPG: u16 = 15;
    pub const ACK: u16 = 16;
    pub const PIDFD: u16 = 17;
    pub const TICKET: u16 = 18;
    pub const WHO: u16 = 19;
    // (20 was `FORWARD`, gone with a true `exec`)
    /// Ask for what the server holds for this connection (after [`super::ASK`]): `x[0]` is how many messages the caller has had this
    /// way. The reply is the next one ([`super::push`]'s status in `a`, bit 31 of it a released child; what the push has in `a`, `b`
    /// and `x[0]` to `x[2]` is in `b`, `x[0]` and `x[1..=2]`) and in `x[3]` the number with it; `a` 0 when there is nothing.
    pub const FETCH: u16 = 21;
    /// The caller listens on a channel. Handles: a duplicate of its receiving end (which shows it holds it; the server takes its koid
    /// and closes it) and one end of a channel whose other end the caller keeps while it listens. A second `LISTEN` on the same end
    /// replaces the first.
    pub const LISTEN: u16 = 22;
    /// Who listens on the channel end of koid `x[0]` (the peer of the end a connector holds): `a`, or `NO_PROCESS`.
    pub const LISTENER: u16 = 23;
    pub const EXEC_PREPARE: u16 = 24;
    pub const EXEC_COMMIT: u16 = 25;
    pub const EXEC_ABORT: u16 = 26;
    pub const EXEC_WHO: u16 = 27;
    /// The caller's children, a page at a time ([`super::child`]).
    pub const CHILDREN: u16 = 28;
    /// A child that ended without ever being a process, under the PID the caller reserved for it.
    pub const ENDED: u16 = 29;
    pub const QUEUE: u16 = 30;
    /// `x[0]` a real-time signal, `x[1]` how many records of the batch of it that was written here were taken: the batch is given
    /// back (before `EXEC_COMMIT`). Written and not answered.
    pub const RETURN: u16 = 31;
    pub const TERMINAL: u16 = 32;
    pub const TCSETPGRP: u16 = 33;
    pub const TCGETPGRP: u16 = 34;
    /// The terminal's page (SGN11).
    pub const TTYPAGE: u16 = 35;
    /// May a background caller read or write the terminal (SGN11)?
    pub const TTYCHECK: u16 = 36;
    /// Set the terminal's `TOSTOP` flag (SGN11).
    pub const TTYSET: u16 = 37;
}

/// **The terminal's channel** (SGN10): one end is `consoled`'s, the other `pidd`'s ([`op::TERMINAL`]). No message is written on it. `consoled`
/// sets these user bits on `pidd`'s end (`object_signal_peer`, which is never refused and never full, so a key's signal is never lost) and
/// `pidd` clears them and sends the signal to the terminal's foreground process group. A bit set twice before `pidd` looks is one signal.
pub mod ttysig {
    /// The terminal hung up: SIGHUP to the session's leader and the foreground group, then SIGCONT to their stopped members.
    pub const HUP: u32 = 1 << 24;
    pub const INT: u32 = 1 << 25;
    pub const QUIT: u32 = 1 << 26;
    pub const TSTP: u32 = 1 << 27;
    /// The escape key: SIGKILL to the foreground group, never to the session leader's.
    pub const KILL: u32 = 1 << 28;
    pub const ALL: u32 = HUP | INT | QUIT | TSTP | KILL;
}

/// The flags of `REAP`.
pub mod reap {
    /// The stop or going on `x[1]` was waited for; the child stays.
    pub const TOOK: u16 = 1;
}

/// A record of `CHILDREN`.
pub mod child {
    pub const RUNNING: u32 = 1;
    /// `sig` and `told` say which signal, and whether it has been waited for.
    pub const STOPPED: u32 = 2;
    /// It went on, and that has not been waited for.
    pub const CONTINUED: u32 = 3;
    /// `code` is its exit code.
    pub const ENDED: u32 = 4;

    /// Its bytes: seven `u32`.
    pub const BYTES: usize = 28;
    pub const PER_REPLY: usize = (super::MAX_REPLY_BYTES - super::REPLY_BYTES) / BYTES;

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct Record {
        pub pid: u32,
        pub pgrp: u32,
        /// Of the last stop or going on (0: none).
        pub turn: u32,
        pub state: u32,
        pub sig: u8,
        pub told: bool,
        pub code: i32,
        /// The PID's koid (0: it has no process, or none yet).
        pub koid: u64,
    }

    impl Record {
        pub fn to_bytes(&self) -> [u8; BYTES] {
            let state = self.state | u32::from(self.sig) << 8 | u32::from(self.told) << 16;
            let words = [
                self.pid,
                self.pgrp,
                self.turn,
                state,
                self.code as u32,
                self.koid as u32,
                (self.koid >> 32) as u32,
            ];
            let mut out = [0u8; BYTES];
            for (at, w) in out.as_chunks_mut::<4>().0.iter_mut().zip(words) {
                *at = w.to_le_bytes();
            }
            out
        }

        pub fn decode(b: &[u8]) -> Option<Record> {
            let word = |n: usize| crate::rd_u32(b, 4 * n);
            let state = word(3)?;
            Some(Record {
                pid: word(0)?,
                pgrp: word(1)?,
                turn: word(2)?,
                state: state & 0xff,
                sig: (state >> 8) as u8,
                told: state >> 16 & 1 != 0,
                code: word(4)? as i32,
                koid: u64::from(word(5)?) | u64::from(word(6)?) << 32,
            })
        }
    }
}

/// The flags of `EXEC_COMMIT`.
pub mod exec {
    /// The request's second handle is the new program's strings.
    pub const STRINGS: u16 = 1;
}

/// The user signal bit the server raises on the connection's holder's end when it cannot write to it for want of memory or quota:
/// "ask me" ([`op::FETCH`]). The holder clears it before it asks.
pub const ASK: u32 = 1 << 24;

/// The flags of `QUEUE`.
pub mod queue {
    /// The request carries a new stash: the writing end, then the reading end.
    pub const STASH: u16 = 1;
}

/// The bytes of one record of a [`push::QUEUED`]: `si_code` (4 bytes), 4 of zero, the value (8).
pub const RECORD_BYTES: usize = 16;
/// The bytes of the most records one message carries.
pub const BATCH_BYTES: usize = 32 * RECORD_BYTES;

/// The flags of `SIGNAL`.
pub mod signal {
    /// Only if the PID is still the process with this koid (a `pidfd`).
    pub const KOID: u16 = 1;
    /// The caller's own PID only: take the default action of `b` (a stop signal the caller has taken itself and does not catch).
    pub const DEFAULT: u16 = 2;
}

/// The `status` of what the server writes unasked.
pub mod push {
    /// `a`: the signal in the low byte and its `si_code` (an `i8`) in the next, `b`: the sender's PID (0: none), `x[1]` and `x[2]`:
    /// the low and high halves of the value.
    pub const SIGNAL: i32 = 1;
    /// `a`: the new parent (0: not in view).
    pub const PPID: i32 = 2;
    /// `a`: the new process group.
    pub const PGRP: i32 = 3;
    /// `a`: the child, `b`: its exit code, `x[0]`: 1 if its entry is gone (the parent ignores SIGCHLD), `x[1]` and `x[2]`: the low
    /// and high halves of the koid of its process (the latest, after an `exec`: `REAP` takes that or the PID's koid), which names it to
    /// `REAP` (its PID may be another's by then).
    pub const EXITED: i32 = 4;
    /// `a`: the child, `b`: the signal that stopped it.
    pub const STOPPED: i32 = 5;
    /// `a`: the child.
    pub const CONTINUED: i32 = 6;
    /// `a`: the child, `b`: its process group now.
    /// (7 was the report of a child that handles SIGINT, retired by SGN10.)
    pub const MOVED: i32 = 8;
    /// `a`: a reservation `CHILDREN` told of that was not used: there is no such child.
    pub const GONE: i32 = 9;
    /// Queued real-time signals of one sender: `a`: the signal, `b`: the sender's PID, `x[1]`: how many; then that many records of
    /// [`super::RECORD_BYTES`]. `x[0]`: 1 if more of the signal are queued behind these (written once these are acknowledged).
    pub const QUEUED: i32 = 10;
    /// `x[1]` and `x[2]`: the low and high halves of the number of a chain the caller started ([`super::reserve::CHAIN`]) that has no
    /// live member left (D39).
    pub const CHAIN_ENDED: i32 = 11;
}

/// The flags of `HELLO`.
pub mod hello {
    /// The request carries the caller's signal sets: a program's start is one call.
    pub const SETS: u16 = 1;
    /// The caller reads no events of its children (it waits on their handles): it is written none.
    pub const NO_EVENTS: u16 = 2;
}

/// The flags of `RESERVE` (those of `pidtable`).
pub mod reserve {
    /// A new scope nested in the caller's.
    pub const NEW_SCOPE: u16 = 1;
    /// A `fork`: the child starts with the caller's caught, ignored and blocked sets. Only the caller starts it: if the caller ends first
    /// and the process bound was never started, the server ends it.
    pub const FORK: u16 = 2;
    /// A new session and process group.
    pub const NEW_SESSION: u16 = 4;
    /// The server reaps it when it ends.
    pub const AUTOREAP: u16 = 8;
    /// The new process ignores and blocks nothing, whatever its parent does.
    pub const DEFAULTS: u16 = 16;
    /// The child starts a chain (D39), numbered `x[0]` by the caller.
    pub const CHAIN: u16 = 32;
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
    /// POSIX's EPERM.
    pub const PERMISSION: i32 = 7;
    /// `SETPGID` of a child that runs its own image (EACCES).
    pub const ACCESS: i32 = 8;
    /// `QUEUE`: send a stash with the request.
    pub const NEED_STASH: i32 = 9;
    /// `QUEUE`: the sender cannot pay for one more queued signal (EAGAIN).
    pub const LIMIT: i32 = 10;
    /// The caller's session has no controlling terminal (ENOTTY).
    pub const NO_TERMINAL: i32 = 11;
    /// `TCSETPGRP` from a background group: SIGTTOU was sent to it; ask again once it goes on (EINTR where it is caught).
    pub const BACKGROUND: i32 = 12;
    /// `TCSETPGRP` from an orphaned background group, which no signal could ever set going again (EIO).
    pub const ORPHANED: i32 = 13;
}

/// **The terminal's page** (SGN11): 32-bit words `pidd` writes and every process of the terminal's session may map and read. A terminal client
/// compares [`ttypage::FG`] with its own group before a read (and a write under [`ttypage::TOSTOP`]): an agreement, as job control is, not a lock.
pub mod ttypage {
    /// The foreground group (0: none).
    pub const FG: usize = 0;
    /// Whether a background write stops the job.
    pub const TOSTOP: usize = 4;
    pub const BYTES: usize = 8;
}

/// The count of the foreground group's changes, as the user bits of the terminal's channel and socket carry it: the `gen % COUNT`th
/// of the sets of four of the eight bits. Any two differ in a bit each has and the other lacks, so a wait for [`wake`](ttygen::wake)
/// ends at whatever count comes next (short of `COUNT` changes unseen by the console server, which copies them).
pub mod ttygen {
    /// Every user bit of a channel or socket.
    pub const ALL: u32 = 0xff00_0000;
    /// The sets of four of eight.
    pub const COUNT: u32 = 70;

    /// The bits of generation `gen`.
    pub const fn bits(gen: u32) -> u32 {
        let mut left = gen % COUNT;
        let mut set = 0u32;
        loop {
            if set.count_ones() == 4 {
                if left == 0 {
                    return set << 24;
                }
                left -= 1;
            }
            set += 1;
        }
    }

    /// What a reader that saw `seen` of the bits on its end, **before** it looked at the page, waits for: a bit that was not up.
    pub const fn wake(seen: u32) -> u32 {
        ALL & !seen
    }
}

/// Flags of [`op::TTYCHECK`].
pub mod ttycheck {
    /// A write (SIGTTOU, only under `TOSTOP`); without it a read (SIGTTIN).
    pub const WRITE: u16 = 1;
    /// The calling thread blocks the signal: a read is then refused and a write let through.
    pub const BLOCKS: u16 = 2;
}

/// Flags of [`op::TCSETPGRP`].
pub mod tcset {
    /// The calling thread blocks SIGTTOU: from the background the call is let through and no signal is sent.
    pub const BLOCKS_TTOU: u16 = 1;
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

#[cfg(test)]
mod ttygen_tests {
    use super::ttygen::{bits, wake, ALL, COUNT};

    #[test]
    fn a_wait_ends_at_any_other_count_and_not_at_the_one_seen() {
        for a in 0..COUNT {
            assert_eq!(bits(a).count_ones(), 4);
            assert_eq!(bits(a) & !ALL, 0);
            assert_eq!(bits(a) & wake(bits(a)), 0);
            for b in 0..COUNT {
                assert_eq!(a == b, bits(b) & wake(bits(a)) == 0, "{a} {b}");
            }
        }
        assert_eq!(bits(COUNT), bits(0));
    }
}
