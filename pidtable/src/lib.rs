//! `pidtable` (SGN6): what `pidd` knows about processes, with no system call in it. PIDs, parents, groups, sessions, **scopes** (OD435,
//! OD441: nested like Linux's PID namespaces) and each process's caught, ignored, blocked and pending signal sets.
//!
//! **Indexes, so that nothing walks all processes.** PIDs are a map; a parent's children, a group's members, a session's groups and a
//! scope's members and nested scopes are intrusive lists through the entries; what `/proc` lists for a scope (itself and the scopes
//! nested in it) is an ordered set per scope, to which an entry is added in each of its scope's ancestors (at most 33).
//!
//! **The view check is O(1)**: a scope holds its depth and its ancestors, `ancestors[depth]` being itself. A target is in view of a
//! caller's scope when `target.depth >= caller.depth` and `target.ancestors[caller.depth] == caller`.
//!
//! **The life of an entry.** [`Table::reserve`] makes it (`Reserved`), [`Table::bind`] makes it `Running`, [`Table::exit`] ends it: its
//! children go to the starter of its session's leader, a slice at a time ([`Table::step`]), and it stays (`Exited`) until its parent
//! [`Table::reap`]s it, unless the parent ignores SIGCHLD, it was reserved with `AUTOREAP`, or it was itself left an orphan.
//!
//! **Chains** (D39). A process of no chain may start one ([`Table::reserve_chain`]): the new process and every process made under it
//! are its members, whatever `exec`, `setsid`, `setpgid` or a change of parent does, and a member can start none, so none leaves. A
//! reservation is a member until it is bound and ended or given up, and one given up reserves nothing more. A process starts chains
//! only while it runs, and no more than [`MAX_CHAINS`] held at once. When the last has gone its maker is owed
//! [`Message::ChainEnded`], from room made with the chain.
//!
//! Every mutating operation that can allocate does so before it changes anything: a refusal leaves the table as it was. `exit`,
//! `cancel`, `reap` and `step` allocate nothing.
#![no_std]
#![forbid(unsafe_code)]

use core::cell::Cell;
use falloc::{FMap, FSet, FVec, NoMemory, Reserved};

mod queue;
use queue::RT_COUNT;
pub use queue::{
    NoStash, Record, Sent, Siginfo, Stash, BATCH, RT_BITS, RT_FIRST, RT_LAST, SI_QUEUE, SI_USER,
};

pub type Pid = u32;
/// The most chains one process has started and the table still holds: those with a member and those ended that it has not been
/// written of. A record is the server's memory, so one that does not read cannot have it grow without end.
pub const MAX_CHAINS: u32 = 4096;
/// PIDs are `1..PID_LIMIT`; they rise and wrap past the ones in use.
pub const PID_LIMIT: Pid = 1 << 22;
/// The deepest a scope may be (the root's depth is 0), Linux's limit for nested PID namespaces.
pub const MAX_DEPTH: usize = 32;
/// The first process: `init`, in the root scope.
pub const INIT: Pid = 1;
const SIGHUP: u32 = 1;
const SIGINT: u32 = 2;
const SIGQUIT: u32 = 3;
const SIGCHLD: u32 = 17;
const SIGKILL: u32 = 9;
const SIGCONT: u32 = 18;
const SIGSTOP: u32 = 19;
const SIGTSTP: u32 = 20;
const SIGTTIN: u32 = 21;
const SIGTTOU: u32 = 22;
const SIGURG: u32 = 23;
const SIGWINCH: u32 = 28;
/// The exit code of a process a signal's default action ends is `SIGNALED_BASE - signal` (OD122); SIGKILL's is -1.
pub const SIGNALED_BASE: i32 = -2000;

/// A scope's number: never used again.
pub type ScopeId = u64;
pub const ROOT_SCOPE: ScopeId = 1;

/// The flags of [`Table::reserve`].
pub mod flags {
    /// A new scope nested in the reserver's.
    pub const NEW_SCOPE: u16 = 1;
    /// A `fork`: the caught, ignored and blocked sets are the parent's (a started program's caught ones are back to default).
    pub const FORK: u16 = 2;
    /// A new session and process group, led by the new process.
    pub const NEW_SESSION: u16 = 4;
    /// Nobody will reap it: it goes when it ends.
    pub const AUTOREAP: u16 = 8;
    /// The new process ignores and blocks nothing, whatever its parent does (a shell's programs, for what an interactive shell ignores).
    pub const DEFAULTS: u16 = 16;
    /// The new process starts a **chain** ([`super::Table::reserve_chain`], D39): it and every process made under it are counted.
    pub const CHAIN: u16 = 32;
    pub const ALL: u16 = 63;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    NoMemory,
    /// No such process, or out of view (ESRCH).
    NoProcess,
    /// A scope deeper than [`MAX_DEPTH`].
    TooDeep,
    /// No PID is free.
    Full,
    BadArgument,
    /// POSIX's EPERM.
    Permission,
    /// `setpgid` of a child that runs its own image (EACCES).
    Access,
    /// The caller's session has no controlling terminal (ENOTTY).
    NoTerminal,
    /// `tcsetpgrp` from a background group that is orphaned: no SIGTTOU may stop it (EIO).
    Orphaned,
}

/// A terminal's number (never 0, never used again).
pub type TermId = u64;

/// A key of the terminal, or what else it does to the foreground group ([`Table::tty_signal`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// INTR: SIGINT.
    Int,
    /// SIGQUIT.
    Quit,
    /// SUSP: SIGTSTP.
    Tstp,
    /// The escape key (OD436): SIGKILL, never to the session leader's group.
    Kill,
}

/// What [`Table::tcsetpgrp`] came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tcset {
    /// The group is the terminal's foreground group.
    Set(TermId),
    /// The caller is in the background: SIGTTOU is queued for its group ([`Table::tty_step`]) and nothing changed.
    Background,
}

/// What is queued for a group's members (`Group::due`).
mod due {
    /// SIGHUP, then SIGCONT to a stopped member (a hang-up).
    pub const HUP: u16 = 1;
    pub const INT: u16 = 2;
    pub const QUIT: u16 = 4;
    pub const TSTP: u16 = 8;
    pub const KILL: u16 = 16;
    pub const TTOU: u16 = 32;
    /// Look for a member that keeps the group from being orphaned.
    pub const CHECK: u16 = 64;
    /// It is orphaned with stopped members: SIGHUP, then SIGCONT, to every member.
    pub const ORPHAN: u16 = 128;
    pub const TTIN: u16 = 256;
}

/// The most members [`Table::tcsetpgrp`] looks at to see whether the caller's group is orphaned.
const ORPHAN_LOOK: usize = 256;

impl From<NoMemory> for Error {
    fn from(_: NoMemory) -> Error {
        Error::NoMemory
    }
}

/// A child as its parent's next image is told of it (`Table::children_page`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Child {
    pub pid: Pid,
    pub pgrp: Pid,
    /// Which of its stops and goings on was the last ([`Table::turn`]): one written to the parent with an older number is stale.
    pub turn: u32,
    pub state: ChildState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildState {
    /// Reserved and not yet bound: it becomes a process, or it is [`Message::Gone`].
    Reserved,
    Running,
    /// `told`: the parent has [taken](Table::took) this stop. `turn` names it.
    Stopped {
        sig: u32,
        told: bool,
    },
    /// It went on, and the parent has not taken that.
    Continued,
    /// Ended and not reaped.
    Ended(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Reserved,
    Running,
    Exited(i32),
}

/// What the caller of [`Table::raise`] is to do to the process with its handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Nothing,
    /// End it with this exit code.
    Kill(i32),
    Suspend,
    Resume,
}

/// What is owed to a process's connection (`Table::next_message`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Message {
    /// A caught or blocked signal. It stays pending until [`Table::ack`].
    Signal(u32),
    /// Its parent is this now.
    Ppid(Pid),
    /// Its process group is this now (another set it).
    Pgrp(Pid),
    /// A child ended with `code`. `released`: its entry is gone as this is sent (the parent ignores SIGCHLD), and there is nothing to reap.
    Exited {
        child: Pid,
        code: i32,
        released: bool,
    },
    /// A child stopped by signal `sig`, or went on.
    Stopped {
        child: Pid,
        sig: u32,
        /// Which of its stops and goings on this is ([`Table::turn`]).
        turn: u32,
    },
    Continued {
        child: Pid,
        turn: u32,
    },
    /// A child is in this process group now.
    Moved {
        child: Pid,
        pgrp: Pid,
    },
    /// `n` queued real-time signals `sig` from one sender ([`Table::records`]). They stay queued until [`Table::ack`].
    Queued {
        sig: u32,
        n: u32,
    },
    /// A reservation that was [listed](Table::children_page) to its parent was not used: there is no such child.
    Gone {
        child: Pid,
    },
    /// The chain this process started with the number `tag` ([`Table::reserve_chain`]) has no live member left (D39).
    ChainEnded {
        tag: u64,
    },
    /// Something is owed to a connection that is [held](Table::hold): nothing is written to it; its holder is told to ask
    /// ([`Table::fetch`]). Telling takes no memory.
    Ask,
}

/// What a walk goes over (`Table::walk`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Group(Pid),
    /// Everyone in the scope and the scopes nested in it.
    Scope(ScopeId),
}

mod news {
    pub const EXIT: u8 = 1;
    pub const STOP: u8 = 2;
    pub const CONT: u8 = 4;
    pub const MOVED: u8 = 16;
    pub const GONE: u8 = 32;
}

mod tell {
    pub const PPID: u8 = 1;
    pub const PGRP: u8 = 2;
}

/// What a signal sent to a process comes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Signal 0: it exists and is in view.
    Exists,
    Ignored,
    /// Caught or blocked: in the pending set.
    Kept,
    /// The default action.
    Default,
}

/// A link of an intrusive list (0: none).
#[derive(Debug, Clone, Copy, Default)]
struct Link<K> {
    prev: K,
    next: K,
}

struct Entry<T> {
    ppid: Pid,
    pgid: Pid,
    sid: Pid,
    scope: ScopeId,
    state: State,
    /// Which entry this is of all that ever had its number.
    serial: u64,
    caught: u64,
    ignored: u64,
    blocked: u64,
    pending: u64,
    /// The `siginfo` of each pending standard signal: the first one's.
    info: [Siginfo; RT_FIRST as usize],
    /// The real-time signals pending with no record (raised for a group, a scope or by the server): one of each, and who raised the
    /// last of each; those of them written as such; and the ones with records queued.
    bare: u64,
    bare_sender: [Pid; RT_COUNT],
    sent_bare: u64,
    queued_sigs: u64,
    /// It has had a stash (room to discard them is kept), is on the queue of those to discard, and what of it is to be discarded:
    /// these signals' records numbered below `purge_before`.
    has_queue: bool,
    purge_queued: bool,
    purge_mask: u64,
    purge_before: [u64; RT_COUNT],
    /// Of the pending ones, those written to the connection and not acknowledged, and those sent again since.
    sent: u64,
    again: u64,
    /// It runs an image of its own (it was not made by a `fork`): its parent cannot move it to another group.
    image: bool,
    stopped: bool,
    stop_sig: u8,
    /// Counts its stops and goings on, and whether its parent has taken the last one (`Table::took`).
    turn: u32,
    took: bool,
    /// The entries below this [`Entry::serial`] were made before its last `exec`: its children among them are what
    /// [`Table::children_page`] answers.
    before: u64,
    /// Listed to its parent while reserved: an unused one is then told of.
    listed: bool,
    code: i32,
    /// What it has to tell its parent (`news`), and its place on the parent's list of such children.
    news: u8,
    news_link: Link<Pid>,
    news_head: Pid,
    news_tail: Pid,
    /// What it has to be told (`tell`).
    tell: u8,
    /// Between [`Table::exec_prepare`] and the end of that `exec`: nothing is written to a connection of it.
    execing: bool,
    /// An act that ends it has been answered: no `exec` is committed for it any more.
    killed: bool,
    /// It wants no events of its children (they go as they end): `init`, `sessiond` and the shell, which watch by handles or not at all.
    no_events: bool,
    /// Its place on the queue of connections with something to be written, whether it is on it, and whether its connection is full.
    ready: Link<Pid>,
    queued_ready: bool,
    full: bool,
    /// A write to the connection was refused for room: nothing is written to it until its holder has fetched everything owed.
    held: bool,
    /// How many messages the holder has fetched, and the last of them (sent again if the holder says it did not get it).
    fetched: u32,
    last_fetched: Option<Message>,
    autoreap: bool,
    /// Reaped (or to be) while its children were still being moved: it goes when they are.
    doomed: bool,
    child_head: Pid,
    sibling: Link<Pid>,
    member: Link<Pid>,
    /// The next entry whose children wait to be moved (`Table::orphaning`), and whether this one is on that queue.
    orphaning: Pid,
    queued: bool,
    /// Counted in its scopes' totals.
    bound: bool,
    /// The chain it is a live member of (0: none; [`Table::leave_chain`] clears it), and the ended chains it made and has not been
    /// written of, oldest first ([`Chain::next`]).
    chain: u64,
    ended_head: u64,
    ended_tail: u64,
    /// How many chain records name it as maker ([`MAX_CHAINS`]).
    chains_made: u32,
    data: T,
}

struct Chain {
    /// Who hears of its end, and which entry of that number it is ([`Entry::serial`]).
    maker: Pid,
    serial: u64,
    /// The maker's number for it.
    tag: u64,
    /// The entries that are `Running`, or reserved and not given up.
    members: u32,
    /// The next on the maker's list of ended chains.
    next: u64,
}

struct Group {
    sid: Pid,
    /// The scope it was made in (its leader's): a process that does not see that scope does not see the group.
    scope: ScopeId,
    /// In order of PID, so that a walk that is sliced goes on from a number whatever has left or joined meanwhile.
    members: FSet<Pid>,
    /// The session's other groups.
    link: Link<Pid>,
    /// How many of its members are stopped.
    stopped: u32,
    /// The signals queued for its members ([`due`]) and those being given now, the last member served, and its place on the queue of
    /// groups with something due (`Table::due_head`).
    due: u16,
    doing: u16,
    cursor: Pid,
    on_queue: bool,
    queue: Link<Pid>,
}

impl Group {
    fn new(sid: Pid, scope: ScopeId, members: FSet<Pid>, link: Link<Pid>) -> Group {
        Group {
            sid,
            scope,
            members,
            link,
            stopped: 0,
            due: 0,
            doing: 0,
            cursor: 0,
            on_queue: false,
            queue: Link::default(),
        }
    }
}

struct Session {
    group_head: Pid,
    /// Who the orphans of the session go to: the parent its leader had when the session was made, and which entry that was
    /// ([`Entry::serial`]: a number let go and given again is another process).
    starter: Pid,
    starter_serial: u64,
    /// Its controlling terminal (0: none) and the terminal's foreground group.
    term: TermId,
    fg: Pid,
    /// Whether a background write to the terminal stops the job.
    tostop: bool,
    /// The terminal is in [`Table::changed`].
    noted: bool,
}

struct Scope {
    depth: u8,
    ancestors: [ScopeId; MAX_DEPTH + 1],
    member_head: Pid,
    nested_head: ScopeId,
    /// The parent scope's other nested scopes.
    link: Link<ScopeId>,
    /// Every entry of this scope and of the scopes nested in it.
    subtree: FSet<Pid>,
    /// Of those, the ones bound (`Running` or `Exited`), and the ones `Running`.
    total: u32,
    running: u32,
    last: Pid,
}

/// The snapshot of an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Info {
    pub pid: Pid,
    pub ppid: Pid,
    pub pgid: Pid,
    pub sid: Pid,
    pub scope: ScopeId,
    pub depth: u8,
    pub state: State,
    pub caught: u64,
    pub ignored: u64,
    pub blocked: u64,
    pub pending: u64,
}

pub struct Table<T, Q = NoStash> {
    queues: queue::Queues<Q>,
    entries: FMap<Pid, Entry<T>>,
    groups: FMap<Pid, Group>,
    sessions: FMap<Pid, Session>,
    scopes: FMap<ScopeId, Scope>,
    chains: FMap<u64, Chain>,
    next_chain: u64,
    next_pid: Pid,
    next_scope: ScopeId,
    orphaning: Pid,
    orphaning_tail: Pid,
    /// The next [`Entry::serial`].
    next_serial: u64,
    work: Cell<u64>,
    ready_head: Pid,
    ready_tail: Pid,
    /// The terminals, each with its session.
    terminals: FMap<TermId, Pid>,
    next_term: TermId,
    /// The terminals whose foreground group or `TOSTOP` changed since [`Table::take_changed`] last named them (room for each is made with it).
    changed: FVec<TermId>,
    /// The groups with signals to give.
    due_head: Pid,
    due_tail: Pid,
}

fn bit(sig: u32) -> u64 {
    1u64 << (sig - 1)
}

/// The head of the list after `k` (which is on no list) is put at its front: `link` reads and writes the links of a member.
macro_rules! push_front {
    ($map:expr, $head:expr, $k:expr, $link:ident) => {{
        let old = $head;
        if old != 0 {
            if let Some(o) = $map.get_mut(&old) {
                o.$link.prev = $k;
            }
        }
        if let Some(e) = $map.get_mut(&$k) {
            e.$link.prev = 0;
            e.$link.next = old;
        }
        $head = $k;
    }};
}

impl<T> Table<T> {
    /// A table with `init` (PID 1) in the root scope, leading the first session, that queues nothing.
    pub fn new(init: T) -> Result<Table<T>, Error> {
        Table::with_queues(init)
    }
}

impl<T, Q: Stash> Table<T, Q> {
    /// A table as [`Table::new`] makes it, whose real-time signals queue in stashes of `Q`.
    pub fn with_queues(init: T) -> Result<Table<T, Q>, Error> {
        let mut t = Table {
            queues: queue::Queues::new(),
            entries: FMap::new(),
            groups: FMap::new(),
            sessions: FMap::new(),
            scopes: FMap::new(),
            chains: FMap::new(),
            next_chain: 1,
            next_pid: INIT + 1,
            next_scope: ROOT_SCOPE + 1,
            orphaning: 0,
            orphaning_tail: 0,
            next_serial: 1,
            work: Cell::new(0),
            ready_head: 0,
            ready_tail: 0,
            terminals: FMap::new(),
            next_term: 1,
            changed: FVec::new(),
            due_head: 0,
            due_tail: 0,
        };
        t.entries.reserve(1)?;
        t.groups.reserve(1)?;
        t.sessions.reserve(1)?;
        t.scopes.reserve(1)?;
        let mut ancestors = [0; MAX_DEPTH + 1];
        ancestors[0] = ROOT_SCOPE;
        let mut subtree = FSet::new();
        subtree.try_insert(INIT)?;
        let _ = t.scopes.insert_reserved(
            ROOT_SCOPE,
            Scope {
                depth: 0,
                ancestors,
                member_head: INIT,
                nested_head: 0,
                link: Link::default(),
                subtree,
                total: 1,
                running: 1,
                last: INIT,
            },
        );
        let _ = t.sessions.insert_reserved(
            INIT,
            Session {
                group_head: INIT,
                starter: INIT,
                starter_serial: 0,
                term: 0,
                fg: 0,
                tostop: false,
                noted: false,
            },
        );
        let mut members = FSet::new();
        members.try_insert(INIT)?;
        let _ = t
            .groups
            .insert_reserved(INIT, Group::new(INIT, ROOT_SCOPE, members, Link::default()));
        let _ = t.entries.insert_reserved(
            INIT,
            Entry {
                ppid: 0,
                pgid: INIT,
                sid: INIT,
                scope: ROOT_SCOPE,
                state: State::Running,
                serial: 0,
                caught: 0,
                ignored: 0,
                blocked: 0,
                pending: 0,
                info: [Siginfo::default(); RT_FIRST as usize],
                bare: 0,
                bare_sender: [0; RT_COUNT],
                sent_bare: 0,
                queued_sigs: 0,
                has_queue: false,
                purge_queued: false,
                purge_mask: 0,
                purge_before: [0; RT_COUNT],
                sent: 0,
                again: 0,
                image: true,
                stopped: false,
                stop_sig: 0,
                turn: 0,
                took: false,
                before: 0,
                listed: false,
                code: 0,
                news: 0,
                news_link: Link::default(),
                news_head: 0,
                news_tail: 0,
                tell: 0,
                execing: false,
                killed: false,
                no_events: true,
                ready: Link::default(),
                queued_ready: false,
                full: false,
                held: false,
                fetched: 0,
                last_fetched: None,
                autoreap: false,
                doomed: false,
                child_head: 0,
                sibling: Link::default(),
                member: Link::default(),
                orphaning: 0,
                queued: false,
                bound: true,
                chain: 0,
                ended_head: 0,
                ended_tail: 0,
                chains_made: 0,
                data: init,
            },
        );
        Ok(t)
    }

    /// The chains the table holds: those with a member, and those ended whose maker has not been written to.
    pub fn chains(&self) -> usize {
        self.chains.len()
    }

    /// Records touched so far (a test shows that a call costs the same with many processes as with few).
    pub fn work(&self) -> u64 {
        self.work.get()
    }

    fn touch(&self) {
        self.work.set(self.work.get() + 1);
    }

    fn entry(&self, pid: Pid) -> Option<&Entry<T>> {
        self.touch();
        self.entries.get(&pid)
    }

    fn entry_mut(&mut self, pid: Pid) -> Option<&mut Entry<T>> {
        self.touch();
        self.entries.get_mut(&pid)
    }

    fn scope(&self, id: ScopeId) -> Option<&Scope> {
        self.touch();
        self.scopes.get(&id)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn info(&self, pid: Pid) -> Option<Info> {
        let e = self.entry(pid)?;
        let depth = self.scope(e.scope)?.depth;
        Some(Info {
            pid,
            ppid: e.ppid,
            pgid: e.pgid,
            sid: e.sid,
            scope: e.scope,
            depth,
            state: e.state,
            caught: e.caught,
            ignored: e.ignored,
            blocked: e.blocked,
            pending: e.pending,
        })
    }

    pub fn data(&self, pid: Pid) -> Option<&T> {
        self.entry(pid).map(|e| &e.data)
    }

    pub fn data_mut(&mut self, pid: Pid) -> Option<&mut T> {
        self.entry_mut(pid).map(|e| &mut e.data)
    }

    /// Is `target` in the view of the scope `from`: `from` itself or a scope nested in it.
    pub fn in_view(&self, from: ScopeId, target: Pid) -> bool {
        let Some(scope) = self.entry(target).map(|e| e.scope) else {
            return false;
        };
        self.scope_in_view(from, scope)
    }

    /// Is the scope `scope` `from` itself or nested in it (false for one that is gone).
    pub fn scope_in_view(&self, from: ScopeId, scope: ScopeId) -> bool {
        let (Some(c), Some(s)) = (self.scope(from), self.scope(scope)) else {
            return false;
        };
        s.depth >= c.depth && s.ancestors[c.depth as usize] == from
    }

    /// Does the process `caller` see `target`.
    pub fn sees(&self, caller: Pid, target: Pid) -> bool {
        match self.entry(caller) {
            Some(e) => {
                let s = e.scope;
                self.in_view(s, target)
            }
            None => false,
        }
    }

    fn free_pid(&mut self) -> Result<Pid, Error> {
        // (the cursor passes each number in use once in a turn of the whole range, so a search is one step on average)
        for _ in 1..PID_LIMIT {
            let p = self.next_pid;
            self.next_pid = if p + 1 >= PID_LIMIT { INIT + 1 } else { p + 1 };
            self.touch();
            if !self.entries.contains_key(&p)
                && !self.groups.contains_key(&p)
                && !self.sessions.contains_key(&p)
            {
                return Ok(p);
            }
        }
        Err(Error::Full)
    }

    /// Put the cursor at `p` (a test of the wrap).
    pub fn set_next_pid(&mut self, p: Pid) {
        self.next_pid = p.clamp(INIT + 1, PID_LIMIT - 1);
    }

    /// A new entry, a child of `parent`: its PID. `data` is dropped on a refusal.
    pub fn reserve(&mut self, parent: Pid, fl: u16, data: T) -> Result<Pid, Error> {
        self.reserve_chain(parent, fl, 0, data)
    }

    /// [`Table::reserve`], with `tag` the number of the chain that [`flags::CHAIN`] starts.
    pub fn reserve_chain(&mut self, parent: Pid, fl: u16, tag: u64, data: T) -> Result<Pid, Error> {
        if fl & !flags::ALL != 0 {
            return Err(Error::BadArgument);
        }
        let p = self.entry(parent).ok_or(Error::NoProcess)?;
        // (a reservation given up that its parent has not heard of yet is still here, and is in no chain any more)
        if matches!(p.state, State::Exited(_)) || p.news & news::GONE != 0 {
            return Err(Error::NoProcess);
        }
        let (mut pgid, mut sid, pscope) = (p.pgid, p.sid, p.scope);
        let (mut chain, parent_serial) = (p.chain, p.serial);
        let new_chain = fl & flags::CHAIN != 0;
        // (a member of one cannot leave it: its maker would be told it has ended while what it made lives. And only a process that
        // runs starts one: it is the one that can hear of it)
        if new_chain && (chain != 0 || p.state != State::Running) {
            return Err(Error::Permission);
        }
        if new_chain && p.chains_made >= MAX_CHAINS {
            return Err(Error::Full);
        }
        let fork = fl & flags::FORK != 0;
        let keep = fl & flags::DEFAULTS == 0;
        let caught = if fork && keep { p.caught } else { 0 };
        let (ignored, blocked) = if keep { (p.ignored, p.blocked) } else { (0, 0) };
        let s = self.scope(pscope).ok_or(Error::NoProcess)?;
        let (depth, mut ancestors) = (s.depth as usize, s.ancestors);
        let new_scope = fl & flags::NEW_SCOPE != 0;
        if new_scope && depth >= MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        let pid = self.free_pid()?;
        // every allocation, before anything is changed
        self.entries.reserve(1)?;
        let mut new_members = FSet::new();
        if fl & flags::NEW_SESSION != 0 {
            self.sessions.reserve(1)?;
            self.groups.reserve(1)?;
            new_members.reserve(1)?;
        } else {
            self.groups
                .get_mut(&pgid)
                .ok_or(Error::NoProcess)?
                .members
                .reserve(1)?;
        }
        for &a in &ancestors[..=depth] {
            self.scopes
                .get_mut(&a)
                .ok_or(Error::NoProcess)?
                .subtree
                .reserve(1)?;
        }
        let mut new_subtree = FSet::new();
        if new_scope {
            self.scopes.reserve(1)?;
            new_subtree.reserve(1)?;
        }
        if new_chain {
            self.chains.reserve(1)?;
        }

        // (from here nothing can refuse)
        let mut scope = pscope;
        if new_scope {
            scope = self.next_scope;
            self.next_scope += 1;
            ancestors[depth + 1] = scope;
            let _ = new_subtree.insert_reserved(pid);
            let _ = self.scopes.insert_reserved(
                scope,
                Scope {
                    depth: (depth + 1) as u8,
                    ancestors,
                    member_head: 0,
                    nested_head: 0,
                    link: Link::default(),
                    subtree: new_subtree,
                    total: 0,
                    running: 0,
                    last: 0,
                },
            );
            let head = self.scopes.get(&pscope).map_or(0, |s| s.nested_head);
            let mut head_now = head;
            push_front!(self.scopes, head_now, scope, link);
            if let Some(s) = self.scopes.get_mut(&pscope) {
                s.nested_head = head_now;
            }
        }
        for &a in &ancestors[..=depth] {
            self.touch();
            if let Some(s) = self.scopes.get_mut(&a) {
                let _ = s.subtree.insert_reserved(pid);
            }
        }
        let serial = self.next_serial;
        self.next_serial += 1;
        if new_chain {
            chain = self.next_chain;
            self.next_chain += 1;
            let _ = self.chains.insert_reserved(
                chain,
                Chain {
                    maker: parent,
                    serial: parent_serial,
                    tag,
                    members: 0,
                    next: 0,
                },
            );
            if let Some(p) = self.entry_mut(parent) {
                p.chains_made += 1;
            }
        }
        if let Some(c) = self.chains.get_mut(&chain) {
            c.members += 1;
        }
        if fl & flags::NEW_SESSION != 0 {
            (pgid, sid) = (pid, pid);
            let starter_serial = self.entry(parent).map_or(0, |e| e.serial);
            let _ = self.sessions.insert_reserved(
                pid,
                Session {
                    group_head: pid,
                    starter: parent,
                    starter_serial,
                    term: 0,
                    fg: 0,
                    tostop: false,
                    noted: false,
                },
            );
            let _ = self
                .groups
                .insert_reserved(pid, Group::new(pid, scope, new_members, Link::default()));
        }
        let _ = self.entries.insert_reserved(
            pid,
            Entry {
                ppid: parent,
                pgid,
                sid,
                scope,
                state: State::Reserved,
                serial,
                caught,
                ignored,
                blocked,
                pending: 0,
                info: [Siginfo::default(); RT_FIRST as usize],
                bare: 0,
                bare_sender: [0; RT_COUNT],
                sent_bare: 0,
                queued_sigs: 0,
                has_queue: false,
                purge_queued: false,
                purge_mask: 0,
                purge_before: [0; RT_COUNT],
                sent: 0,
                again: 0,
                image: !fork,
                stopped: false,
                stop_sig: 0,
                turn: 0,
                took: false,
                before: 0,
                listed: false,
                code: 0,
                news: 0,
                news_link: Link::default(),
                news_head: 0,
                news_tail: 0,
                tell: 0,
                execing: false,
                killed: false,
                no_events: false,
                ready: Link::default(),
                queued_ready: false,
                full: false,
                held: false,
                fetched: 0,
                last_fetched: None,
                autoreap: fl & flags::AUTOREAP != 0,
                doomed: false,
                child_head: 0,
                sibling: Link::default(),
                member: Link::default(),
                orphaning: 0,
                queued: false,
                bound: false,
                chain,
                ended_head: 0,
                ended_tail: 0,
                chains_made: 0,
                data,
            },
        );
        self.link_child(parent, pid);
        if let Some(g) = self.groups.get_mut(&pgid) {
            let _ = g.members.insert_reserved(pid);
        }
        self.linked(pid);
        let mut head = self.scopes.get(&scope).map_or(0, |s| s.member_head);
        push_front!(self.entries, head, pid, member);
        if let Some(s) = self.scopes.get_mut(&scope) {
            s.member_head = head;
        }
        self.touch();
        Ok(pid)
    }

    fn link_child(&mut self, parent: Pid, pid: Pid) {
        let mut head = self.entry(parent).map_or(0, |e| e.child_head);
        push_front!(self.entries, head, pid, sibling);
        if let Some(e) = self.entry_mut(parent) {
            e.child_head = head;
        }
    }

    fn unlink_child(&mut self, parent: Pid, link: Link<Pid>) {
        if link.prev != 0 {
            if let Some(e) = self.entry_mut(link.prev) {
                e.sibling.next = link.next;
            }
        } else if let Some(e) = self.entry_mut(parent) {
            e.child_head = link.next;
        }
        if link.next != 0 {
            if let Some(e) = self.entry_mut(link.next) {
                e.sibling.prev = link.prev;
            }
        }
    }

    /// The new process is made: the reservation is a running process. What was sent to it meanwhile is applied by [`Table::held`].
    pub fn bind(&mut self, pid: Pid) -> Result<(), Error> {
        let e = self.entry_mut(pid).ok_or(Error::NoProcess)?;
        if e.state != State::Reserved {
            return Err(Error::BadArgument);
        }
        e.state = State::Running;
        e.bound = true;
        let scope = e.scope;
        self.count(scope, 1, 1, pid);
        self.mark_ready(pid);
        Ok(())
    }

    /// Add to the counts of `scope` and of each of its ancestors (at most 33 steps).
    fn count(&mut self, scope: ScopeId, total: i32, running: i32, last: Pid) {
        let Some(s) = self.scope(scope) else {
            return;
        };
        let (depth, ancestors) = (s.depth as usize, s.ancestors);
        for &a in &ancestors[..=depth] {
            self.touch();
            if let Some(s) = self.scopes.get_mut(&a) {
                s.total = s.total.wrapping_add_signed(total);
                s.running = s.running.wrapping_add_signed(running);
                if last != 0 {
                    s.last = last;
                }
            }
        }
    }

    /// `pid` is no longer a live member of its chain (once: it has ended, or its reservation is given up). The maker of a chain left
    /// with none is owed the news; one that has gone takes the record with it.
    fn leave_chain(&mut self, pid: Pid) {
        let Some(e) = self.entry_mut(pid) else {
            return;
        };
        let id = core::mem::take(&mut e.chain);
        let Some(c) = self.chains.get_mut(&id) else {
            return;
        };
        c.members = c.members.saturating_sub(1);
        if c.members != 0 {
            return;
        }
        let (maker, serial) = (c.maker, c.serial);
        let Some(tail) = self
            .entry(maker)
            .filter(|m| m.serial == serial && !matches!(m.state, State::Exited(_)))
            .map(|m| m.ended_tail)
        else {
            self.chains.remove(&id);
            return;
        };
        if let Some(t) = self.chains.get_mut(&tail) {
            t.next = id;
        }
        if let Some(m) = self.entry_mut(maker) {
            if tail == 0 {
                m.ended_head = id;
            }
            m.ended_tail = id;
        }
        self.mark_ready(maker);
    }

    /// The oldest ended chain on `maker`'s list goes: it has been written of, or its maker is no more.
    fn pop_ended(&mut self, maker: Pid) {
        let Some(head) = self.entry(maker).map(|m| m.ended_head) else {
            return;
        };
        let Some(c) = self.chains.remove(&head) else {
            return;
        };
        if let Some(m) = self.entry_mut(maker) {
            m.chains_made -= 1;
            m.ended_head = c.next;
            if c.next == 0 {
                m.ended_tail = 0;
            }
        }
    }

    /// The reservation was not used. A parent that had it [listed](Table::children_page) is told ([`Message::Gone`]) before the entry goes.
    pub fn cancel(&mut self, pid: Pid, released: &mut dyn FnMut(Pid, T)) {
        let Some(e) = self.entry(pid).filter(|e| e.state == State::Reserved) else {
            return;
        };
        let (ppid, listed) = (e.ppid, e.listed);
        if listed && self.entry(ppid).is_some_and(|p| !p.no_events) {
            self.leave_chain(pid);
            self.add_news(ppid, pid, news::GONE);
        } else {
            self.end(pid, None, released);
        }
    }

    /// `parent`'s reservation `pid` stands for a child that ended with `code` without ever being a process (a `vfork` child whose `exec`
    /// failed): an ended child, that the parent has not to be told of. `false` if it is no reservation of `parent`.
    pub fn end_reserved(&mut self, parent: Pid, pid: Pid, code: i32) -> bool {
        let Some(e) = self.entry_mut(pid).filter(|e| {
            // (nor one given up already, which its parent is yet to be told of)
            parent != 0
                && e.ppid == parent
                && e.state == State::Reserved
                && e.news & news::GONE == 0
        }) else {
            return false;
        };
        let (scope, pgid) = (e.scope, e.pgid);
        // (a reservation is a link of its group to its parent's, as a process is)
        let was_link = self.links(pid);
        if let Some(e) = self.entry_mut(pid) {
            (e.state, e.code, e.bound) = (State::Exited(code), code, true);
        }
        self.leave_chain(pid);
        self.count(scope, 1, 0, pid);
        if was_link {
            self.check_orphaned(pgid);
        }
        true
    }

    /// The parent has waited for the stop or going on `turn` of its child `pid`: a later image of it is not told of that one again.
    pub fn took(&mut self, parent: Pid, pid: Pid, turn: u32) {
        let Some(e) = self
            .entry_mut(pid)
            .filter(|e| e.ppid == parent && e.turn == turn)
        else {
            return;
        };
        e.took = true;
        // (it knows: one it heard from the list is not then written to it as well)
        let (news, left) = (e.news, e.news & !(news::STOP | news::CONT));
        if left == news {
            return;
        }
        if left == 0 {
            self.drop_news(pid);
        } else if let Some(e) = self.entry_mut(pid) {
            e.news = left;
        }
    }

    /// Which stop or going on of `pid` is the last.
    pub fn turn(&self, pid: Pid) -> u32 {
        self.entry(pid).map_or(0, |e| e.turn)
    }

    /// The children `parent` had at its last [`Table::exec_commit`] (none it has made since), at most `max` a call, from the one `cursor` names (0, or a number that is no child of it any more: from
    /// the first, and the caller may be given some again): each as it is now. The answer is the cursor to go on from (0: no more). No
    /// child made before the `exec` joins the list during a walk, and none made after is answered, so none is missed.
    pub fn children_page(
        &mut self,
        parent: Pid,
        cursor: Pid,
        max: usize,
        f: &mut dyn FnMut(Child),
    ) -> Pid {
        let Some(p) = self.entry(parent) else {
            return 0;
        };
        let (head, ignores, before) = (p.child_head, p.ignored & bit(SIGCHLD) != 0, p.before);
        let mut at = match self.entry(cursor) {
            Some(c) if cursor != 0 && c.ppid == parent => cursor,
            _ => head,
        };
        for _ in 0..max {
            self.touch();
            let Some(c) = self.entry_mut(at) else {
                return 0;
            };
            let next = c.sibling.next;
            let state = match c.state {
                _ if c.serial >= before => None,
                State::Reserved if c.news & news::GONE != 0 => None,
                State::Reserved => {
                    c.listed = true;
                    Some(ChildState::Reserved)
                }
                // (one to be told of as released, and then gone: it is nothing to wait for)
                State::Exited(_) if ignores && c.news & news::EXIT != 0 => None,
                State::Exited(code) => Some(ChildState::Ended(code)),
                State::Running if c.stopped => Some(ChildState::Stopped {
                    sig: u32::from(c.stop_sig),
                    told: c.took,
                }),
                State::Running if c.turn != 0 && !c.took => Some(ChildState::Continued),
                State::Running => Some(ChildState::Running),
            };
            if let Some(state) = state {
                let (pgrp, turn) = (c.pgid, c.turn);
                f(Child {
                    pid: at,
                    pgrp,
                    turn,
                    state,
                });
            }
            at = next;
        }
        at
    }

    /// The process ended. Its children are moved by [`Table::step`].
    pub fn exit(&mut self, pid: Pid, code: i32, released: &mut dyn FnMut(Pid, T)) {
        if self.entry(pid).is_some_and(|e| e.state == State::Running) {
            self.end(pid, Some(code), released);
        }
    }

    fn end(&mut self, pid: Pid, code: Option<i32>, released: &mut dyn FnMut(Pid, T)) {
        if pid == INIT {
            return;
        }
        let Some(e) = self.entry_mut(pid) else {
            return;
        };
        let was_running = e.state == State::Running;
        let (was_stopped, pgid, sid) = (e.stopped, e.pgid, e.sid);
        let parent = e.ppid;
        // (was it what kept its group from being orphaned?)
        let was_link = self.entry(parent).is_some_and(|p| {
            !matches!(p.state, State::Exited(_)) && p.sid == sid && p.pgid != pgid
        });
        let Some(e) = self.entry_mut(pid) else {
            return;
        };
        e.state = State::Exited(code.unwrap_or(0));
        e.code = code.unwrap_or(0);
        e.stopped = false;
        e.pending = 0;
        e.sent = 0;
        e.again = 0;
        e.tell = 0;
        e.execing = false;
        (e.bare, e.sent_bare, e.queued_sigs) = (0, 0, 0);
        let discard = (e.has_queue && !e.purge_queued).then_some((e.serial, pid));
        e.purge_queued |= e.has_queue;
        let (scope, ppid, autoreap, has_children) =
            (e.scope, e.ppid, e.autoreap, e.child_head != 0);
        if let Some(item) = discard {
            // (room was made with the first stash)
            let _ = self.queues.push_purge(item);
        }
        self.unready(pid);
        while self.entry(pid).is_some_and(|e| e.ended_head != 0) {
            self.pop_ended(pid);
        }
        self.leave_chain(pid);
        // (the controlling process of a terminal ended: SIGHUP, then SIGCONT, to the foreground group, and the session has no terminal
        // any more (POSIX))
        if was_running && pid == sid {
            self.lose_terminal(sid);
        }
        if was_stopped {
            if let Some(g) = self.groups.get_mut(&pgid) {
                g.stopped = g.stopped.saturating_sub(1);
            }
        }
        if was_link {
            self.check_orphaned(pgid);
        }
        if was_running {
            self.count(scope, 0, -1, 0);
        }
        if has_children {
            if let Some(e) = self.entry_mut(pid) {
                e.queued = true;
            }
            if self.orphaning_tail != 0 {
                let tail = self.orphaning_tail;
                if let Some(t) = self.entry_mut(tail) {
                    t.orphaning = pid;
                }
            } else {
                self.orphaning = pid;
            }
            self.orphaning_tail = pid;
        }
        // (nothing to wait for: an unused reservation is nobody's zombie, and a parent that ignores SIGCHLD and hears nothing has no waiter)
        let dropped = self.entry(ppid).is_none_or(|p| {
            p.ignored & bit(SIGCHLD) != 0 && (p.no_events || p.state != State::Running)
        });
        if code.is_none() || autoreap || dropped {
            self.release(pid, released);
        } else {
            // (a parent that ignores SIGCHLD and does hear is told all the same, and the entry goes as it is told: its waiter learns that
            // the child is over)
            self.add_news(ppid, pid, news::EXIT);
        }
    }

    /// The parent has waited for `pid`, or will not: an ended child goes now; a running one (its waiter saw its end before this table did, or
    /// wants nothing of it) goes when it ends. `false` if `pid` is no running or ended child of `parent`.
    pub fn reap(&mut self, parent: Pid, pid: Pid, released: &mut dyn FnMut(Pid, T)) -> bool {
        let Some(e) = self
            .entry_mut(pid)
            .filter(|e| parent != 0 && e.ppid == parent)
        else {
            return false;
        };
        match e.state {
            State::Reserved => false,
            State::Running => {
                e.autoreap = true;
                true
            }
            State::Exited(_) => {
                self.release(pid, released);
                true
            }
        }
    }

    /// Take an ended entry out of every index (when its children have been moved).
    fn release(&mut self, pid: Pid, released: &mut dyn FnMut(Pid, T)) {
        let Some(e) = self.entry_mut(pid) else {
            return;
        };
        if e.child_head != 0 || e.queued {
            e.doomed = true;
            return;
        }
        self.drop_news(pid);
        self.unready(pid);
        let Some(e) = self.entries.remove(&pid) else {
            return;
        };
        self.unlink_child(e.ppid, e.sibling);
        self.leave_group(pid, e.pgid);
        // its scope
        if e.member.prev != 0 {
            if let Some(x) = self.entry_mut(e.member.prev) {
                x.member.next = e.member.next;
            }
        } else if let Some(s) = self.scopes.get_mut(&e.scope) {
            s.member_head = e.member.next;
        }
        if e.member.next != 0 {
            if let Some(x) = self.entry_mut(e.member.next) {
                x.member.prev = e.member.prev;
            }
        }
        if e.bound {
            self.count(e.scope, -1, 0, 0);
        }
        self.drop_member(e.scope, pid);
        released(pid, e.data);
    }

    /// Take `pid` out of group `pgid`, and with the last member the group goes, and with the last group the session.
    fn leave_group(&mut self, pid: Pid, pgid: Pid) {
        let empty = self.groups.get_mut(&pgid).is_some_and(|g| {
            g.members.remove(&pid);
            g.members.is_empty()
        });
        if !empty {
            return;
        }
        self.unqueue(pgid);
        let Some(g) = self.groups.remove(&pgid) else {
            return;
        };
        // (the number is free again: a terminal that still held it would reach whatever group, of whatever session, gets it next)
        if self.sessions.get(&g.sid).is_some_and(|s| s.fg == pgid) {
            self.set_fg(g.sid, 0);
        }
        if g.link.prev != 0 {
            if let Some(x) = self.groups.get_mut(&g.link.prev) {
                x.link.next = g.link.next;
            }
        } else if let Some(s) = self.sessions.get_mut(&g.sid) {
            s.group_head = g.link.next;
        }
        if g.link.next != 0 {
            if let Some(x) = self.groups.get_mut(&g.link.next) {
                x.link.prev = g.link.prev;
            }
        }
        if self.sessions.get(&g.sid).is_some_and(|s| s.group_head == 0) {
            if let Some(s) = self.sessions.remove(&g.sid) {
                self.terminals.remove(&s.term);
            }
        }
    }

    /// Take `pid` out of the ordered sets, and free the scopes that are left with nothing.
    fn drop_member(&mut self, scope: ScopeId, pid: Pid) {
        let Some(s) = self.scope(scope) else {
            return;
        };
        let (depth, ancestors) = (s.depth as usize, s.ancestors);
        for d in (0..=depth).rev() {
            let a = ancestors[d];
            self.touch();
            let Some(s) = self.scopes.get_mut(&a) else {
                continue;
            };
            s.subtree.remove(&pid);
            if a == ROOT_SCOPE || s.member_head != 0 || s.nested_head != 0 {
                continue;
            }
            let Some(s) = self.scopes.remove(&a) else {
                continue;
            };
            if s.link.prev != 0 {
                if let Some(x) = self.scopes.get_mut(&s.link.prev) {
                    x.link.next = s.link.next;
                }
            } else if let Some(p) = self.scopes.get_mut(&ancestors[d - 1]) {
                p.nested_head = s.link.next;
            }
            if s.link.next != 0 {
                if let Some(x) = self.scopes.get_mut(&s.link.next) {
                    x.link.prev = s.link.prev;
                }
            }
        }
    }

    /// Are there children to move.
    pub fn busy(&self) -> bool {
        self.orphaning != 0 || self.queues.busy()
    }

    /// Move at most `max` orphans to their new parents: whether more are left.
    pub fn step(&mut self, max: usize, released: &mut dyn FnMut(Pid, T)) -> bool {
        let mut left = max;
        while left > 0 && self.orphaning != 0 {
            let dead = self.orphaning;
            let Some(d) = self.entry(dead) else {
                self.orphaning = 0;
                self.orphaning_tail = 0;
                break;
            };
            let (child, sid, doomed, next) = (d.child_head, d.sid, d.doomed, d.orphaning);
            let dead_group = d.pgid;
            if child == 0 {
                self.orphaning = next;
                if next == 0 {
                    self.orphaning_tail = 0;
                }
                if let Some(d) = self.entry_mut(dead) {
                    d.orphaning = 0;
                    d.queued = false;
                }
                if doomed {
                    self.release(dead, released);
                }
                continue;
            }
            left -= 1;
            let heir = self.heir(sid, dead);
            // (a reservation that was to be told of as unused goes: the parent to tell is no more)
            let unused = self.entry(child).is_some_and(|c| c.news & news::GONE != 0);
            self.drop_news(child);
            let unwanted = self.entry(heir).is_none_or(|h| {
                h.no_events || h.state != State::Running && h.ignored & bit(SIGCHLD) != 0
            });
            let Some(c) = self.entry_mut(child) else {
                break;
            };
            let (link, exited) = (c.sibling, matches!(c.state, State::Exited(_)));
            let lost = (!exited && c.sid == sid && c.pgid != dead_group).then_some(c.pgid);
            c.ppid = heir;
            // (an heir that hears of no children reaps none)
            c.autoreap |= unwanted;
            c.tell |= tell::PPID;
            self.unlink_child(dead, link);
            self.link_child(heir, child);
            if let Some(g) = lost {
                self.check_orphaned(g);
            }
            if unused {
                self.end(child, None, released);
            } else if exited {
                if unwanted {
                    self.release(child, released);
                } else {
                    self.add_news(heir, child, news::EXIT);
                }
            } else {
                self.mark_ready(child);
            }
        }
        let purging = self.purge_step(left);
        self.orphaning != 0 || purging
    }

    /// The starter of the leader of `dead`'s session, or `init`.
    fn heir(&self, sid: Pid, dead: Pid) -> Pid {
        let (h, serial) = self
            .sessions
            .get(&sid)
            .map_or((INIT, 0), |s| (s.starter, s.starter_serial));
        match self.entry(h) {
            Some(e) if h != dead && e.serial == serial && !matches!(e.state, State::Exited(_)) => h,
            _ => INIT,
        }
    }

    /// The process tells what it catches, ignores and blocks.
    pub fn set_sets(
        &mut self,
        pid: Pid,
        caught: u64,
        ignored: u64,
        blocked: u64,
    ) -> Result<(), Error> {
        let never = bit(SIGKILL) | bit(SIGSTOP);
        let e = self.entry_mut(pid).ok_or(Error::NoProcess)?;
        // (POSIX: a signal that is now ignored and was not is discarded, blocked or not)
        let newly = ignored & !never & !e.ignored;
        e.pending &= !(newly & !RT_BITS);
        e.again &= !(newly & !RT_BITS);
        e.caught = caught & !never;
        e.ignored = ignored & !never;
        e.blocked = blocked & !never;
        // (the queued ones; and what was kept for a mask that no longer blocks it)
        let gone = (newly | ignored & !blocked) & RT_BITS;
        self.discard(pid, gone);
        self.mark_ready(pid);
        Ok(())
    }

    /// The process wants no events of its children from now on.
    pub fn no_events(&mut self, pid: Pid) {
        if let Some(e) = self.entry_mut(pid) {
            e.no_events = true;
        }
    }

    /// `caller` sends `sig` (0: only asks) to `target`: what it comes to, and what is to be done to the process with its handle.
    pub fn signal(
        &mut self,
        caller: Pid,
        target: Pid,
        sig: u32,
    ) -> Result<(Disposition, Act), Error> {
        let info = Siginfo {
            sender: caller,
            code: SI_USER,
            value: 0,
        };
        self.signal_as(caller, target, sig, info)
    }

    fn signal_as(
        &mut self,
        caller: Pid,
        target: Pid,
        sig: u32,
        info: Siginfo,
    ) -> Result<(Disposition, Act), Error> {
        if sig > 64 {
            return Err(Error::BadArgument);
        }
        if !self.sees(caller, target) {
            return Err(Error::NoProcess);
        }
        let e = self.entry(target).ok_or(Error::NoProcess)?;
        if sig == 0 {
            return Ok((Disposition::Exists, Act::Nothing));
        }
        let b = bit(sig);
        let told = if e.ignored & b != 0 && e.blocked & b == 0 {
            Disposition::Ignored
        } else if e.state == State::Reserved
            || (e.caught | e.blocked) & b != 0 && sig != SIGKILL && sig != SIGSTOP
        {
            Disposition::Kept
        } else {
            Disposition::Default
        };
        self.note(target, sig, info);
        Ok((told, self.act_on(target, sig)))
    }

    /// What `siginfo` is to say of `sig`, about to be raised: the first of a pending standard signal is kept.
    fn note(&mut self, pid: Pid, sig: u32, info: Siginfo) {
        let Some(e) = self.entry_mut(pid) else {
            return;
        };
        if sig >= RT_FIRST {
            e.bare_sender[(sig - RT_FIRST) as usize] = info.sender;
            return;
        }
        let b = bit(sig);
        if e.pending & b == 0 || e.sent & b != 0 && e.again & b == 0 {
            e.info[sig as usize] = info;
        }
    }

    /// The `siginfo` of a signal written as [`Message::Signal`].
    pub fn siginfo(&self, pid: Pid, sig: u32) -> Siginfo {
        self.entry(pid)
            .map_or(Siginfo::default(), |e| match e.info.get(sig as usize) {
                Some(&i) => i,
                None => Siginfo {
                    sender: e
                        .bare_sender
                        .get(sig.wrapping_sub(RT_FIRST) as usize)
                        .map_or(0, |&s| s),
                    code: SI_USER,
                    value: 0,
                },
            })
    }

    /// Signal `sig` for `target`, raised by `caller` (a walk of a group or a scope).
    pub fn raise_from(&mut self, caller: Pid, target: Pid, sig: u32) -> Act {
        if (1..=64).contains(&sig) {
            let info = Siginfo {
                sender: caller,
                code: SI_USER,
                value: 0,
            };
            self.note(target, sig, info);
        }
        self.act_on(target, sig)
    }

    // ---- exec (SGN9): another process takes this one's place under its PID ----

    /// `caller` is about to have another process in its place. Until [`Table::exec_commit`] or [`Table::exec_abort`] what is sent to it is
    /// kept and nothing is written to a connection of it. A second call starts the `exec` again.
    pub fn exec_prepare(&mut self, pid: Pid) -> Result<(), Error> {
        if pid == INIT {
            return Err(Error::Permission);
        }
        let e = self.entry_mut(pid).ok_or(Error::NoProcess)?;
        if e.state != State::Running {
            return Err(Error::NoProcess);
        }
        e.execing = true;
        Ok(())
    }

    /// The `exec` failed: the process is as it was, and is told what was kept.
    pub fn exec_abort(&mut self, pid: Pid) {
        if let Some(e) = self.entry_mut(pid).filter(|e| e.execing) {
            e.execing = false;
            self.mark_ready(pid);
        }
    }

    /// Whether an `exec` of `pid` can still be committed.
    pub fn may_commit(&self, pid: Pid) -> bool {
        self.entry(pid)
            .is_some_and(|e| e.execing && !e.killed && e.state == State::Running)
    }

    /// The new process has the PID. Caught signals are at their default, `blocked` is the mask it starts with and `pending` what the old
    /// image had taken and not delivered. What is pending and not blocked is acted on by [`Table::held`], which the caller runs next.
    pub fn exec_commit(&mut self, pid: Pid, blocked: u64, pending: u64) -> Result<(), Error> {
        if !self.may_commit(pid) {
            return Err(Error::Permission);
        }
        let never = bit(SIGKILL) | bit(SIGSTOP);
        let before = self.next_serial;
        let e = self.entry_mut(pid).ok_or(Error::NoProcess)?;
        e.caught = 0;
        e.blocked = blocked & !never;
        e.pending |= pending & !never;
        // (queued records stay: what the old image was written of them and did not acknowledge is written to the new one. A
        // real-time signal handed over as a bit is one with no record)
        e.bare |= pending & RT_BITS;
        (e.sent, e.sent_bare, e.again) = (0, 0, 0);
        // (the new connection has been refused nothing, and has fetched nothing)
        (e.held, e.full, e.fetched, e.last_fetched) = (false, false, 0, None);
        e.image = true;
        e.execing = false;
        e.before = before;
        self.batches_unwritten(pid);
        self.mark_ready(pid);
        Ok(())
    }

    /// Which entry of all that ever had its number `pid` is (0: none).
    pub fn serial(&self, pid: Pid) -> u64 {
        self.entry(pid).map_or(0, |e| e.serial)
    }

    /// Signal `sig` (1 to 64) for `target`, whoever sent it: POSIX's actions for the sets the process told. A caught or blocked signal is
    /// pending until the connection's holder acknowledges it ([`Table::next_message`], [`Table::ack`]).
    pub fn raise(&mut self, target: Pid, sig: u32) -> Act {
        self.raise_from(0, target, sig)
    }

    fn act_on(&mut self, target: Pid, sig: u32) -> Act {
        if sig == 0 || sig > 64 || target == INIT {
            return Act::Nothing;
        }
        let Some(e) = self.entry_mut(target) else {
            return Act::Nothing;
        };
        let b = bit(sig);
        match e.state {
            State::Exited(_) => return Act::Nothing,
            // (not bound yet: nothing is there to act on, so whatever is not ignored is kept for it, SIGKILL too)
            State::Reserved => {
                if e.ignored & b == 0 || e.blocked & b != 0 {
                    e.pending |= b;
                    e.bare |= b & RT_BITS;
                }
                return Act::Nothing;
            }
            State::Running => {}
        }
        let stops = bit(SIGSTOP) | bit(SIGTSTP) | bit(SIGTTIN) | bit(SIGTTOU);
        if sig == SIGCONT {
            e.pending &= !(stops & !e.sent);
            e.again &= !stops;
        } else if stops & b != 0 {
            e.pending &= !(bit(SIGCONT) & !e.sent);
            e.again &= !bit(SIGCONT);
        }
        let handled = (e.caught | e.blocked) & b != 0 && sig != SIGKILL && sig != SIGSTOP;
        if handled {
            if e.sent & b != 0 {
                e.again |= b;
            }
            e.pending |= b;
            e.bare |= b & RT_BITS;
        }
        let (ignored, stopped) = (e.ignored & b != 0, e.stopped);
        if sig == SIGCONT {
            // (the going on happens whatever the process does with the signal)
            let act = self.set_stopped(target, false, 0);
            self.mark_ready(target);
            return if act { Act::Resume } else { Act::Nothing };
        }
        if handled {
            self.mark_ready(target);
            return Act::Nothing;
        }
        if sig == SIGKILL {
            e.killed = true;
            return Act::Kill(-1);
        }
        if sig != SIGSTOP && (ignored || matches!(sig, SIGCHLD | SIGURG | SIGWINCH)) {
            return Act::Nothing;
        }
        if matches!(sig, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU) {
            return if self.set_stopped(target, true, sig) {
                Act::Suspend
            } else {
                Act::Nothing
            };
        }
        if stopped {
            // (POSIX: a stopped process acts on nothing but SIGKILL until it goes on)
            if let Some(e) = self.entry_mut(target) {
                e.pending |= b;
                e.bare |= b & RT_BITS;
            }
            return Act::Nothing;
        }
        if let Some(e) = self.entry_mut(target) {
            e.killed = true;
        }
        Act::Kill(SIGNALED_BASE - sig as i32)
    }

    /// What was kept for a process that could not act (not bound, or stopped) and is not for its connection: the lowest such signal is
    /// taken and applied. Call until it answers `None`.
    pub fn held(&mut self, pid: Pid) -> Option<Act> {
        let e = self.entry_mut(pid)?;
        if e.state != State::Running {
            return None;
        }
        let mut open = e.pending & !e.sent & !(e.caught | e.blocked);
        // (SIGKILL and SIGSTOP kept for a reservation are in no set; a stopped process takes only SIGKILL)
        if e.stopped {
            open &= bit(SIGKILL);
        }
        if open == 0 {
            return None;
        }
        let sig = if open & bit(SIGKILL) != 0 {
            SIGKILL
        } else {
            open.trailing_zeros() + 1
        };
        let (b, ignored) = (bit(sig), e.ignored);
        e.pending &= !b;
        e.bare &= !b;
        if e.queued_sigs & b != 0 && ignored & b != 0 {
            self.discard(pid, b);
        }
        Some(self.act_on(pid, sig))
    }

    /// The connection's holder has taken the signals of `mask`.
    pub fn ack(&mut self, pid: Pid, mask: u64) {
        let Some(e) = self.entry_mut(pid) else {
            return;
        };
        let taken = mask & e.sent;
        // (of the real-time ones: those written with no record, and those written as records)
        let bare = taken & e.sent_bare;
        let mut batches = taken & RT_BITS & !bare;
        e.bare &= !(bare & !e.again);
        e.sent_bare &= !bare;
        e.sent &= !taken;
        e.pending &= !(taken & !RT_BITS & !e.again);
        e.again &= !taken;
        e.pending = e.pending & !bare | (e.queued_sigs | e.bare) & bare;
        while batches != 0 {
            let sig = batches.trailing_zeros() + 1;
            batches &= batches - 1;
            self.batch_taken(pid, sig);
        }
        self.mark_ready(pid);
    }

    /// The holder gives back the batch of `sig` that was written to it, having taken the first `taken` records of it (an `exec`:
    /// its program's copy goes with it). Those go; the rest is written again.
    pub fn returned(&mut self, pid: Pid, sig: u32, taken: u32) {
        if !(RT_FIRST..=RT_LAST).contains(&sig) {
            return;
        }
        let Some(e) = self.entry_mut(pid) else {
            return;
        };
        if e.sent & bit(sig) == 0 || e.sent_bare & bit(sig) != 0 {
            return;
        }
        e.sent &= !bit(sig);
        self.batch_returned(pid, sig, taken);
        self.mark_ready(pid);
    }

    /// The process is stopped or not (`sig`: what stopped it). Whether that is news.
    fn set_stopped(&mut self, pid: Pid, stopped: bool, sig: u32) -> bool {
        let Some(e) = self.entry_mut(pid) else {
            return false;
        };
        if e.state != State::Running || e.stopped == stopped {
            return false;
        }
        e.stopped = stopped;
        e.stop_sig = sig as u8;
        (e.turn, e.took) = (e.turn.wrapping_add(1), false);
        let (ppid, pgid) = (e.ppid, e.pgid);
        if let Some(g) = self.groups.get_mut(&pgid) {
            g.stopped = if stopped {
                g.stopped + 1
            } else {
                g.stopped.saturating_sub(1)
            };
        }
        self.add_news(ppid, pid, if stopped { news::STOP } else { news::CONT });
        true
    }

    /// The kernel says the process has stopped or gone on (someone with its handle did it).
    pub fn stopped(&mut self, pid: Pid, stopped: bool) {
        self.set_stopped(pid, stopped, if stopped { SIGSTOP } else { 0 });
    }

    pub fn is_stopped(&self, pid: Pid) -> bool {
        self.entry(pid).is_some_and(|e| e.stopped)
    }

    // ---- groups and sessions (POSIX's `setpgid`, `setsid`, `getpgid`, `getsid`) ----

    /// `caller` puts `pid` (0: itself) into group `pgid` (0: `pid`'s own number).
    pub fn setpgid(&mut self, caller: Pid, pid: Pid, pgid: Pid) -> Result<(), Error> {
        let pid = if pid == 0 { caller } else { pid };
        let pgid = if pgid == 0 { pid } else { pgid };
        if pgid >= PID_LIMIT {
            return Err(Error::BadArgument);
        }
        let my_sid = self.entry(caller).ok_or(Error::NoProcess)?.sid;
        let e = self.entry(pid).ok_or(Error::NoProcess)?;
        if pid != caller && (e.ppid != caller || matches!(e.state, State::Exited(_))) {
            return Err(Error::NoProcess);
        }
        let (state, image, sid, old) = (e.state, e.image, e.sid, e.pgid);
        if pid != caller && image && state == State::Running {
            return Err(Error::Access);
        }
        // (a session leader, and a child in another session, stay where they are)
        if sid != my_sid || sid == pid {
            return Err(Error::Permission);
        }
        // (a group made in a scope the caller does not see is not there for it)
        let exists = self
            .groups
            .get(&pgid)
            .filter(|g| pgid == pid || self.group_sees(caller, g))
            .map(|g| g.sid);
        if old == pgid {
            return if pgid == pid || exists.is_some() {
                Ok(())
            } else {
                Err(Error::Permission)
            };
        }
        match exists {
            Some(s) if s == sid => {
                self.groups
                    .get_mut(&pgid)
                    .ok_or(Error::NoProcess)?
                    .members
                    .try_insert(pid)?;
            }
            None if pgid == pid => self.new_group(pid, sid)?,
            _ => return Err(Error::Permission),
        }
        // (the new group is made first: leaving the old one may end the session's last other group, not the session)
        self.move_stopped(pid, old, pgid);
        self.leave_group(pid, old);
        if let Some(e) = self.entry_mut(pid) {
            e.pgid = pgid;
            if pid != caller {
                e.tell |= tell::PGRP;
            }
        }
        self.linked(pid);
        self.moved(pid);
        self.mark_ready(pid);
        Ok(())
    }

    fn group_sees(&self, caller: Pid, group: &Group) -> bool {
        self.entry(caller)
            .is_some_and(|e| self.scope_in_view(e.scope, group.scope))
    }

    /// Whether `caller` sees the group `pgid` (one made in its scope or one nested in it).
    pub fn sees_group(&self, caller: Pid, pgid: Pid) -> bool {
        self.groups
            .get(&pgid)
            .is_some_and(|g| self.group_sees(caller, g))
    }

    /// `pid`'s group and session as `caller` may know them: 0 for one made in a scope it does not see.
    pub fn groups_of(&self, caller: Pid, pid: Pid) -> (Pid, Pid) {
        let Some(e) = self.entry(pid) else {
            return (0, 0);
        };
        let seen = |g: Pid| {
            self.groups
                .get(&g)
                .is_some_and(|g| self.group_sees(caller, g))
        };
        // (a session is as visible as its leader's group)
        (
            if seen(e.pgid) { e.pgid } else { 0 },
            if seen(e.sid) { e.sid } else { 0 },
        )
    }

    /// Tell `pid`'s parent its group has changed (a parent that waits for a group's children).
    fn moved(&mut self, pid: Pid) {
        if let Some(ppid) = self.entry(pid).map(|e| e.ppid) {
            self.add_news(ppid, pid, news::MOVED);
        }
    }

    /// The default action of `sig` for a process that has taken the signal itself and found no handler.
    pub fn raise_default(&mut self, pid: Pid, sig: u32) -> Act {
        match sig {
            SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU if self.set_stopped(pid, true, sig) => {
                Act::Suspend
            }
            _ => Act::Nothing,
        }
    }

    /// A new group `pid` of session `sid`, with `pid` in it.
    fn new_group(&mut self, pid: Pid, sid: Pid) -> Result<(), Error> {
        let scope = self.entry(pid).ok_or(Error::NoProcess)?.scope;
        self.groups.reserve(1)?;
        let mut members = FSet::new();
        members.try_insert(pid)?;
        let next = self.sessions.get(&sid).map_or(0, |s| s.group_head);
        let _ = self
            .groups
            .insert_reserved(pid, Group::new(sid, scope, members, Link { prev: 0, next }));
        if next != 0 {
            if let Some(g) = self.groups.get_mut(&next) {
                g.link.prev = pid;
            }
        }
        if let Some(s) = self.sessions.get_mut(&sid) {
            s.group_head = pid;
        }
        Ok(())
    }

    /// A new session and group led by `pid`. Its orphans go where the old session's went.
    pub fn setsid(&mut self, pid: Pid) -> Result<Pid, Error> {
        let e = self.entry(pid).ok_or(Error::NoProcess)?;
        let (sid, old) = (e.sid, e.pgid);
        // (a group's leader, or a number a group still has)
        if old == pid || self.groups.contains_key(&pid) || self.sessions.contains_key(&pid) {
            return Err(Error::Permission);
        }
        let (starter, starter_serial) = self
            .sessions
            .get(&sid)
            .map_or((INIT, 0), |s| (s.starter, s.starter_serial));
        self.sessions.reserve(1)?;
        self.groups.reserve(1)?;
        let mut members = FSet::new();
        members.try_insert(pid)?;
        let scope = self.entry(pid).ok_or(Error::NoProcess)?.scope;
        let stopped = self.entry(pid).is_some_and(|e| e.stopped);
        if let Some(g) = self.groups.get_mut(&old) {
            g.stopped = g.stopped.saturating_sub(u32::from(stopped));
        }
        self.leave_group(pid, old);
        let _ = self.sessions.insert_reserved(
            pid,
            Session {
                group_head: pid,
                starter,
                starter_serial,
                term: 0,
                fg: 0,
                tostop: false,
                noted: false,
            },
        );
        let _ = self
            .groups
            .insert_reserved(pid, Group::new(pid, scope, members, Link::default()));
        if let Some(g) = self.groups.get_mut(&pid) {
            g.stopped = u32::from(stopped);
        }
        if let Some(e) = self.entry_mut(pid) {
            (e.pgid, e.sid) = (pid, pid);
        }
        self.moved(pid);
        Ok(pid)
    }

    /// Up to `max` members of `target` above `after` (in PID order): `Some(cursor)` if more may follow. A walk that is sliced goes on from the
    /// cursor, whatever has left or joined meanwhile.
    pub fn walk(
        &self,
        target: Target,
        after: Pid,
        max: usize,
        f: &mut dyn FnMut(Pid),
    ) -> Option<Pid> {
        let set = match target {
            Target::Group(g) => &self.groups.get(&g)?.members,
            Target::Scope(s) => &self.scope(s)?.subtree,
        };
        let mut last = after;
        let range = set.range((
            core::ops::Bound::Excluded(after),
            core::ops::Bound::Unbounded,
        ));
        for (n, &p) in range.enumerate() {
            if n == max {
                return Some(last);
            }
            last = p;
            self.touch();
            f(p);
        }
        None
    }

    // ---- the controlling terminal (POSIX's job control) and orphaned process groups ----

    /// The session `leader` leads gets a terminal (`TIOCSCTTY`), with the leader's group in the foreground.
    pub fn open_terminal(&mut self, leader: Pid) -> Result<TermId, Error> {
        let e = self.entry(leader).ok_or(Error::NoProcess)?;
        if e.sid != leader || matches!(e.state, State::Exited(_)) {
            return Err(Error::Permission);
        }
        if self.sessions.get(&leader).is_none_or(|s| s.term != 0) {
            return Err(Error::Permission);
        }
        self.terminals.reserve(1)?;
        self.changed.try_reserve(self.terminals.len() + 1)?;
        let term = self.next_term;
        self.next_term += 1;
        let _ = self.terminals.insert_reserved(term, leader);
        if let Some(s) = self.sessions.get_mut(&leader) {
            (s.term, s.fg, s.tostop, s.noted) = (term, leader, false, false);
        }
        self.note_tty(leader);
        Ok(term)
    }

    /// The terminal is gone: its session has none.
    pub fn close_terminal(&mut self, term: TermId) {
        if let Some(sid) = self.terminals.remove(&term) {
            if let Some(s) = self.sessions.get_mut(&sid) {
                (s.term, s.fg) = (0, 0);
            }
        }
    }

    /// Session `sid`'s leader ended: its terminal's foreground group gets SIGHUP and the session loses the terminal.
    fn lose_terminal(&mut self, sid: Pid) {
        let Some(s) = self.sessions.get_mut(&sid).filter(|s| s.term != 0) else {
            return;
        };
        let (term, fg) = (s.term, s.fg);
        self.note_tty(sid);
        if let Some(s) = self.sessions.get_mut(&sid) {
            (s.term, s.fg) = (0, 0);
        }
        self.terminals.remove(&term);
        self.queue_due(fg, due::HUP);
    }

    /// The terminal of `sid` is to be named by [`Table::take_changed`].
    fn note_tty(&mut self, sid: Pid) {
        let Some(s) = self
            .sessions
            .get_mut(&sid)
            .filter(|s| s.term != 0 && !s.noted)
        else {
            return;
        };
        s.noted = true;
        let term = s.term;
        // (room was made as the terminal was)
        self.changed.try_push(term).reserved();
    }

    fn set_fg(&mut self, sid: Pid, fg: Pid) {
        let Some(s) = self.sessions.get_mut(&sid).filter(|s| s.fg != fg) else {
            return;
        };
        s.fg = fg;
        self.note_tty(sid);
    }

    /// A terminal whose foreground group or `TOSTOP` has changed (or that its session has lost) since it was last named.
    pub fn take_changed(&mut self) -> Option<TermId> {
        let term = self.changed.pop()?;
        if let Some(&sid) = self.terminals.get(&term) {
            if let Some(s) = self.sessions.get_mut(&sid) {
                s.noted = false;
            }
        }
        Some(term)
    }

    /// The terminal's foreground group (0: none) and `TOSTOP`; both 0 for a terminal no session has.
    pub fn tty_state(&self, term: TermId) -> (Pid, bool) {
        self.terminals
            .get(&term)
            .and_then(|sid| self.sessions.get(sid))
            .map_or((0, false), |s| (s.fg, s.tostop))
    }

    /// The caller's controlling terminal.
    pub fn tty_of(&self, caller: Pid) -> Result<TermId, Error> {
        let sid = self.entry(caller).ok_or(Error::NoProcess)?.sid;
        let s = self.sessions.get(&sid).filter(|s| s.term != 0);
        s.map(|s| s.term).ok_or(Error::NoTerminal)
    }

    /// `caller` sets its terminal's `TOSTOP`.
    pub fn set_tostop(&mut self, caller: Pid, on: bool) -> Result<(), Error> {
        let sid = self.entry(caller).ok_or(Error::NoProcess)?.sid;
        let s = self.sessions.get_mut(&sid).filter(|s| s.term != 0);
        let s = s.ok_or(Error::NoTerminal)?;
        if s.tostop != on {
            s.tostop = on;
            self.note_tty(sid);
        }
        Ok(())
    }

    /// May `caller` read (or `write`) its terminal (POSIX)? `Ok(false)`: yes. `Ok(true)`: it is in the background, SIGTTIN (SIGTTOU) is queued for
    /// its group and it asks again once it goes on. `Orphaned`: it is refused (EIO), its group being orphaned, or a read with SIGTTIN ignored or
    /// blocked (`blocks`, as [`Table::tcsetpgrp`]'s). A write needs `TOSTOP` to be stopped, and ignoring or blocking SIGTTOU lets it through.
    pub fn tty_check(&mut self, caller: Pid, write: bool, blocks: bool) -> Result<bool, Error> {
        let e = self.entry(caller).ok_or(Error::NoProcess)?;
        let (sig, what) = if write {
            (SIGTTOU, due::TTOU)
        } else {
            (SIGTTIN, due::TTIN)
        };
        let quiet = blocks || (e.ignored | e.blocked) & bit(sig) != 0;
        let (sid, own) = (e.sid, e.pgid);
        let s = self.sessions.get(&sid).filter(|s| s.term != 0);
        let (fg, tostop) = s.map(|s| (s.fg, s.tostop)).ok_or(Error::NoTerminal)?;
        if own == fg || (write && (!tostop || quiet)) {
            return Ok(false);
        }
        if quiet || self.orphaned(caller, own) {
            return Err(Error::Orphaned);
        }
        // (one that is on its way is not sent again, or the group would stop anew just after it went on)
        if self
            .groups
            .get(&own)
            .is_some_and(|g| (g.due | g.doing) & what == 0)
        {
            self.queue_due(own, what);
        }
        Ok(true)
    }

    /// The terminal's session and foreground group.
    pub fn terminal(&self, term: TermId) -> Option<(Pid, Pid)> {
        let sid = *self.terminals.get(&term)?;
        self.sessions.get(&sid).map(|s| (sid, s.fg))
    }

    /// The caller's terminal and its foreground group (0: one the caller does not see; [`PID_LIMIT`], a number no group has, when
    /// the foreground group is gone).
    pub fn tcgetpgrp(&self, caller: Pid) -> Result<Pid, Error> {
        let sid = self.entry(caller).ok_or(Error::NoProcess)?.sid;
        let s = self.sessions.get(&sid).filter(|s| s.term != 0);
        let fg = s.ok_or(Error::NoTerminal)?.fg;
        if fg == 0 {
            return Ok(PID_LIMIT);
        }
        let hidden = self
            .groups
            .get(&fg)
            .is_some_and(|g| !self.group_sees(caller, g));
        Ok(if hidden { 0 } else { fg })
    }

    /// `caller` makes `pgrp` the foreground group of its session's terminal. From the background it gets SIGTTOU unless it ignores or
    /// blocks that signal (POSIX). `blocks`: the calling thread blocks it, which the sets alone do not say (a caught signal is never
    /// reported blocked, and `blocked` is what every thread blocks).
    pub fn tcsetpgrp(&mut self, caller: Pid, pgrp: Pid, blocks: bool) -> Result<Tcset, Error> {
        let e = self.entry(caller).ok_or(Error::NoProcess)?;
        let quiet = blocks || (e.ignored | e.blocked) & bit(SIGTTOU) != 0;
        let (sid, own) = (e.sid, e.pgid);
        let s = self.sessions.get(&sid).filter(|s| s.term != 0);
        let (term, fg) = s.map(|s| (s.term, s.fg)).ok_or(Error::NoTerminal)?;
        if pgrp == 0 || pgrp >= PID_LIMIT {
            return Err(Error::BadArgument);
        }
        // (a group of this session that the caller sees)
        if self
            .groups
            .get(&pgrp)
            .is_none_or(|g| g.sid != sid || !self.group_sees(caller, g))
        {
            return Err(Error::Permission);
        }
        if own != fg && !quiet {
            if self.orphaned(caller, own) {
                return Err(Error::Orphaned);
            }
            // (one that is on its way is not sent again, or the group would stop anew just after it went on)
            if self
                .groups
                .get(&own)
                .is_some_and(|g| (g.due | g.doing) & due::TTOU == 0)
            {
                self.queue_due(own, due::TTOU);
            }
            return Ok(Tcset::Background);
        }
        self.set_fg(sid, pgrp);
        Ok(Tcset::Set(term))
    }

    /// A key of the terminal: its signal is queued for the foreground group. The escape key never reaches the session leader's group.
    pub fn tty_signal(&mut self, term: TermId, key: Key) {
        let Some((sid, fg)) = self.terminal(term) else {
            return;
        };
        let what = match key {
            Key::Int => due::INT,
            Key::Quit => due::QUIT,
            Key::Tstp => due::TSTP,
            Key::Kill if fg == sid => return,
            Key::Kill => due::KILL,
        };
        self.queue_due(fg, what);
    }

    /// The terminal hung up: SIGHUP to the session's leader and the foreground group, then SIGCONT to those of them that are stopped. The
    /// group's is queued; what is to be done to a leader outside it is answered.
    pub fn tty_hangup(&mut self, term: TermId) -> Option<(Pid, Act)> {
        let (sid, fg) = self.terminal(term)?;
        self.queue_due(fg, due::HUP);
        if self.entry(sid).is_none_or(|e| e.pgid == fg) {
            return None;
        }
        Some((sid, self.hup_cont(sid)))
    }

    /// SIGHUP, then SIGCONT if it is stopped.
    fn hup_cont(&mut self, pid: Pid) -> Act {
        let stopped = self.entry(pid).is_some_and(|e| e.stopped);
        let hup = self.raise(pid, SIGHUP);
        if !stopped {
            return hup;
        }
        self.raise(pid, SIGCONT)
    }

    /// Does `pid` keep its group from being orphaned: a live process whose live parent is in its session and another group.
    fn links(&self, pid: Pid) -> bool {
        let Some(e) = self.entry(pid) else {
            return false;
        };
        !matches!(e.state, State::Exited(_))
            && self.entry(e.ppid).is_some_and(|p| {
                !matches!(p.state, State::Exited(_)) && p.sid == e.sid && p.pgid != e.pgid
            })
    }

    /// `pid` has joined its group: a check of that group for being orphaned is moot if it links it.
    fn linked(&mut self, pid: Pid) {
        let Some(pgid) = self.entry(pid).map(|e| e.pgid) else {
            return;
        };
        if self
            .groups
            .get(&pgid)
            .is_some_and(|g| (g.due | g.doing) & due::CHECK != 0)
            && self.links(pid)
        {
            if let Some(g) = self.groups.get_mut(&pgid) {
                g.due &= !due::CHECK;
                g.doing &= !due::CHECK;
            }
        }
    }

    /// Whether `caller`'s group `pgid` is orphaned, as far as the caller and the first [`ORPHAN_LOOK`] members show (a longer group is
    /// taken not to be).
    fn orphaned(&self, caller: Pid, pgid: Pid) -> bool {
        if self.links(caller) {
            return false;
        }
        let Some(g) = self.groups.get(&pgid) else {
            return false;
        };
        g.members.len() <= ORPHAN_LOOK && !g.members.iter().any(|&m| self.links(m))
    }

    /// An exit took a link of group `pgid` away: if it has stopped members, it is looked at.
    fn check_orphaned(&mut self, pgid: Pid) {
        if self.groups.get(&pgid).is_some_and(|g| g.stopped > 0) {
            self.queue_due(pgid, due::CHECK);
        }
    }

    fn move_stopped(&mut self, pid: Pid, from: Pid, to: Pid) {
        if !self.entry(pid).is_some_and(|e| e.stopped) {
            return;
        }
        if let Some(g) = self.groups.get_mut(&from) {
            g.stopped = g.stopped.saturating_sub(1);
        }
        if let Some(g) = self.groups.get_mut(&to) {
            g.stopped += 1;
        }
    }

    fn queue_due(&mut self, pgid: Pid, what: u16) {
        let tail = self.due_tail;
        let Some(g) = self.groups.get_mut(&pgid) else {
            return;
        };
        g.due |= what;
        if g.on_queue {
            return;
        }
        g.on_queue = true;
        g.queue = Link {
            prev: tail,
            next: 0,
        };
        if let Some(t) = self.groups.get_mut(&tail) {
            t.queue.next = pgid;
        } else {
            self.due_head = pgid;
        }
        self.due_tail = pgid;
    }

    fn unqueue(&mut self, pgid: Pid) {
        let Some(g) = self.groups.get_mut(&pgid).filter(|g| g.on_queue) else {
            return;
        };
        g.on_queue = false;
        (g.due, g.doing) = (0, 0);
        let link = g.queue;
        if let Some(x) = self.groups.get_mut(&link.prev) {
            x.queue.next = link.next;
        } else {
            self.due_head = link.next;
        }
        if let Some(x) = self.groups.get_mut(&link.next) {
            x.queue.prev = link.prev;
        } else {
            self.due_tail = link.prev;
        }
    }

    /// Whether any group has signals to be given ([`Table::tty_step`]).
    pub fn signalling(&self) -> bool {
        self.due_head != 0
    }

    /// Give one member of one group what is queued for the group, and answer what is to be done to it. `None`: nothing is queued.
    /// Nothing is allocated, and a signal queued again while its group is being served is served again after.
    pub fn tty_step(&mut self) -> Option<(Pid, Act)> {
        loop {
            let pgid = self.due_head;
            if pgid == 0 {
                return None;
            }
            let g = self.groups.get_mut(&pgid)?;
            if g.doing == 0 {
                // (nothing left: a check that found its link ends here)
                if g.due == 0 {
                    self.unqueue(pgid);
                    continue;
                }
                (g.doing, g.due, g.cursor) = (g.due, 0, 0);
            }
            let next = g
                .members
                .range((
                    core::ops::Bound::Excluded(g.cursor),
                    core::ops::Bound::Unbounded,
                ))
                .next()
                .copied();
            let (doing, stopped) = (g.doing, g.stopped);
            let Some(pid) = next else {
                // (every member has been served; a look that found no link signals them all)
                g.doing = 0;
                let orphaned = doing & due::CHECK != 0 && stopped > 0;
                if orphaned {
                    g.due |= due::ORPHAN;
                }
                // (to the back of the queue if more came meanwhile)
                let more = g.due;
                self.unqueue(pgid);
                if more != 0 {
                    self.queue_due(pgid, more);
                }
                continue;
            };
            g.cursor = pid;
            self.touch();
            if doing & due::CHECK != 0 && self.links(pid) {
                if let Some(g) = self.groups.get_mut(&pgid) {
                    g.doing &= !due::CHECK;
                }
            }
            return Some((pid, self.serve(pid, doing)));
        }
    }

    /// The signals of `doing` for one member: an end of the process wins over a stop or a going on.
    fn serve(&mut self, pid: Pid, doing: u16) -> Act {
        let mut act = Act::Nothing;
        let mut take = |a: Act| {
            if !matches!(act, Act::Kill(_)) && a != Act::Nothing {
                act = a;
            }
        };
        if doing & (due::HUP | due::ORPHAN) != 0 {
            take(self.hup_cont(pid));
        }
        for (b, sig) in [
            (due::INT, SIGINT),
            (due::QUIT, SIGQUIT),
            (due::TSTP, SIGTSTP),
            (due::TTIN, SIGTTIN),
            (due::TTOU, SIGTTOU),
            (due::KILL, SIGKILL),
        ] {
            if doing & b != 0 {
                take(self.raise(pid, sig));
            }
        }
        act
    }

    // ---- what is owed to the connections ----

    fn mark_ready(&mut self, pid: Pid) {
        let tail = self.ready_tail;
        let Some(e) = self.entry_mut(pid) else {
            return;
        };
        if e.queued_ready || e.full || e.state != State::Running || pid == INIT {
            return;
        }
        e.queued_ready = true;
        e.ready = Link {
            prev: tail,
            next: 0,
        };
        if tail != 0 {
            if let Some(t) = self.entry_mut(tail) {
                t.ready.next = pid;
            }
        } else {
            self.ready_head = pid;
        }
        self.ready_tail = pid;
    }

    fn unready(&mut self, pid: Pid) {
        let Some(e) = self.entry_mut(pid) else {
            return;
        };
        if !e.queued_ready {
            return;
        }
        e.queued_ready = false;
        let link = e.ready;
        if link.prev != 0 {
            if let Some(x) = self.entry_mut(link.prev) {
                x.ready.next = link.next;
            }
        } else {
            self.ready_head = link.next;
        }
        if link.next != 0 {
            if let Some(x) = self.entry_mut(link.next) {
                x.ready.prev = link.prev;
            }
        } else {
            self.ready_tail = link.prev;
        }
    }

    /// Put `child` on `parent`'s list of children with something to say.
    fn add_news(&mut self, parent: Pid, child: Pid, what: u8) {
        let Some(tail) = self.entry(parent).map(|p| p.news_tail) else {
            return;
        };
        let wanted = self.entry(parent).is_some_and(|p| !p.no_events);
        let Some(c) = self.entry_mut(child).filter(|_| wanted) else {
            return;
        };
        let listed = c.news != 0;
        // (of a stop and a going on only the later is told)
        if what & (news::STOP | news::CONT) != 0 {
            c.news &= !(news::STOP | news::CONT);
        }
        c.news |= what;
        if !listed {
            c.news_link = Link {
                prev: tail,
                next: 0,
            };
            if tail != 0 {
                if let Some(t) = self.entry_mut(tail) {
                    t.news_link.next = child;
                }
            }
            if let Some(p) = self.entry_mut(parent) {
                if tail == 0 {
                    p.news_head = child;
                }
                p.news_tail = child;
            }
        }
        self.mark_ready(parent);
    }

    /// Take `child` off its parent's list.
    fn drop_news(&mut self, child: Pid) {
        let Some(c) = self.entry_mut(child) else {
            return;
        };
        if c.news == 0 {
            return;
        }
        c.news = 0;
        let (link, parent) = (c.news_link, c.ppid);
        if link.prev != 0 {
            if let Some(x) = self.entry_mut(link.prev) {
                x.news_link.next = link.next;
            }
        } else if let Some(p) = self.entry_mut(parent) {
            p.news_head = link.next;
        }
        if link.next != 0 {
            if let Some(x) = self.entry_mut(link.next) {
                x.news_link.prev = link.prev;
            }
        } else if let Some(p) = self.entry_mut(parent) {
            p.news_tail = link.prev;
        }
    }

    /// The next thing to write to a connection, and whose. Whoever writes it says [`Table::written`], or [`Table::blocked`] if the
    /// connection has no room. Nothing is allocated.
    pub fn next_message(&mut self) -> Option<(Pid, Message)> {
        loop {
            let pid = self.ready_head;
            if pid == 0 {
                return None;
            }
            match self.message_of(pid) {
                Some(m) => return Some((pid, m)),
                None => self.unready(pid),
            }
        }
    }

    /// The first thing owed to `pid`'s connection, whatever its place among the others.
    pub fn message_for(&self, pid: Pid) -> Option<Message> {
        self.message_of(pid)
    }

    fn message_of(&self, pid: Pid) -> Option<Message> {
        let m = self.owed_of(pid)?;
        Some(if self.entry(pid)?.held {
            Message::Ask
        } else {
            m
        })
    }

    /// The first thing owed to `pid`'s connection.
    fn owed_of(&self, pid: Pid) -> Option<Message> {
        let e = self.entry(pid)?;
        if e.execing {
            return None;
        }
        // (a signal whose records are being discarded waits until that is done)
        let open = e.pending & !e.sent & (e.caught | e.blocked) & !(e.purge_mask & !e.bare);
        if open != 0 {
            let sig = open.trailing_zeros() + 1;
            if sig < RT_FIRST || e.bare & bit(sig) != 0 {
                return Some(Message::Signal(sig));
            }
            let n = self.batch(e.serial, sig);
            return Some(Message::Queued { sig, n });
        }
        if e.tell & tell::PPID != 0 {
            let seen = self.in_view(e.scope, e.ppid);
            return Some(Message::Ppid(if seen { e.ppid } else { 0 }));
        }
        if e.tell & tell::PGRP != 0 {
            return Some(Message::Pgrp(self.groups_of(pid, pid).0));
        }
        if let Some(c) = self.chains.get(&e.ended_head) {
            return Some(Message::ChainEnded { tag: c.tag });
        }
        let child = e.news_head;
        if child == 0 {
            return None;
        }
        let ignores = e.ignored & bit(SIGCHLD) != 0;
        let c = self.entry(child)?;
        Some(if c.news & news::GONE != 0 {
            Message::Gone { child }
        } else if c.news & news::MOVED != 0 {
            // (before its end, which says nothing of the group)
            Message::Moved {
                child,
                pgrp: c.pgid,
            }
        } else if c.news & news::EXIT != 0 {
            Message::Exited {
                child,
                code: c.code,
                released: ignores,
            }
        } else if c.news & news::STOP != 0 {
            Message::Stopped {
                child,
                sig: u32::from(c.stop_sig),
                turn: c.turn,
            }
        } else {
            Message::Continued {
                child,
                turn: c.turn,
            }
        })
    }

    /// A write to the connection of `pid` was refused for memory or quota, which no event says is back: what it is owed stays here, to
    /// be fetched. [`Table::next_message`] answers [`Message::Ask`] for it until [`Table::fetch`] finds nothing left.
    pub fn hold(&mut self, pid: Pid) {
        if let Some(e) = self.entry_mut(pid) {
            (e.held, e.full) = (true, false);
        }
        self.mark_ready(pid);
    }

    /// The holder of `pid`'s connection asks for what is owed, one message a call; `have` is how many it has had this way. The answer is
    /// the message (which counts as written) and the number with it. A holder whose `have` is behind did not get the last answer and is
    /// given it again. `None`: nothing is owed, and the connection is written to again.
    pub fn fetch(
        &mut self,
        pid: Pid,
        have: u32,
        released: &mut dyn FnMut(Pid, T),
    ) -> (Option<Message>, u32) {
        let Some(e) = self.entry(pid) else {
            return (None, have);
        };
        let (held, count, last, execing) = (e.held, e.fetched, e.last_fetched, e.execing);
        if have != count && last.is_some() {
            return (last, count);
        }
        // (a connection that is written to is handed nothing here: what was written to it before the ask must be taken first)
        // (one in an `exec` is handed nothing either: what is owed is the new program's, or comes back with the `exec`'s failure)
        if !held || execing {
            // (what it is owed stays listed to be written)
            return (None, count);
        }
        let Some(m) = self.owed_of(pid) else {
            self.unready(pid);
            if let Some(e) = self.entry_mut(pid) {
                e.held = false;
            }
            return (None, count);
        };
        self.written(pid, m, released);
        let count = count.wrapping_add(1);
        if let Some(e) = self.entry_mut(pid) {
            (e.fetched, e.last_fetched) = (count, Some(m));
        }
        (Some(m), count)
    }

    /// `m` of [`Table::next_message`] was written (or, [`Message::Ask`], its holder told).
    pub fn written(&mut self, pid: Pid, m: Message, released: &mut dyn FnMut(Pid, T)) {
        match m {
            Message::Ask => self.unready(pid),
            Message::ChainEnded { .. } => self.pop_ended(pid),
            // (told: it leaves the list now, though its entry stays while what was reserved under it is moved)
            Message::Gone { child } => {
                self.drop_news(child);
                self.end(child, None, released);
            }
            Message::Signal(s) => {
                if let Some(e) = self.entry_mut(pid) {
                    e.sent |= bit(s);
                    e.sent_bare |= bit(s) & RT_BITS;
                }
            }
            Message::Queued { sig, n } => {
                if let Some(e) = self.entry_mut(pid) {
                    e.sent |= bit(sig);
                }
                self.batch_written(pid, sig, n);
            }
            Message::Ppid(_) | Message::Pgrp(_) => {
                let what = if matches!(m, Message::Ppid(_)) {
                    tell::PPID
                } else {
                    tell::PGRP
                };
                if let Some(e) = self.entry_mut(pid) {
                    e.tell &= !what;
                }
            }
            Message::Exited {
                child,
                released: gone,
                ..
            } => {
                self.drop_news(child);
                if gone {
                    self.release(child, released);
                }
            }
            Message::Stopped { child, .. }
            | Message::Continued { child, .. }
            | Message::Moved { child, .. } => {
                let what = match m {
                    Message::Moved { .. } => news::MOVED,
                    _ => news::STOP | news::CONT,
                };
                let left = self.entry(child).map_or(0, |c| c.news & !what);
                if left == 0 {
                    self.drop_news(child);
                } else if let Some(c) = self.entry_mut(child) {
                    c.news = left;
                }
            }
        }
    }

    /// Whether any connection is owed something.
    pub fn owed(&self) -> bool {
        self.ready_head != 0
    }

    /// The connection of `pid` has no room: nothing more is offered for it until [`Table::writable`].
    pub fn blocked(&mut self, pid: Pid) {
        self.unready(pid);
        if let Some(e) = self.entry_mut(pid) {
            e.full = true;
        }
    }

    pub fn writable(&mut self, pid: Pid) {
        if let Some(e) = self.entry_mut(pid) {
            e.full = false;
        }
        self.mark_ready(pid);
    }

    /// The PIDs above `after` that the scope sees (bound ones), at most `max` entries looked at: `Some(cursor)` if more may follow.
    pub fn page(
        &self,
        scope: ScopeId,
        after: Pid,
        max: usize,
        f: &mut dyn FnMut(Pid),
    ) -> Option<Pid> {
        let s = self.scope(scope)?;
        let mut last = after;
        for (n, &p) in s
            .subtree
            .range((
                core::ops::Bound::Excluded(after),
                core::ops::Bound::Unbounded,
            ))
            .enumerate()
        {
            if n == max {
                return Some(last);
            }
            last = p;
            if self.entry(p).is_some_and(|e| e.state != State::Reserved) {
                f(p);
            }
        }
        None
    }

    /// `(running, bound, the last bound PID)` of what the scope sees.
    pub fn summary(&self, scope: ScopeId) -> (u32, u32, Pid) {
        self.scope(scope)
            .map_or((0, 0, 0), |s| (s.running, s.total, s.last))
    }

    /// The children of `pid`, the members of its group, the groups of its session, the members of its scope and the scopes nested in it.
    pub fn children(&self, pid: Pid, f: &mut dyn FnMut(Pid)) {
        let mut at = self.entry(pid).map_or(0, |e| e.child_head);
        while at != 0 {
            f(at);
            at = self.entry(at).map_or(0, |e| e.sibling.next);
        }
    }

    pub fn group_members(&self, pgid: Pid, f: &mut dyn FnMut(Pid)) {
        if let Some(g) = self.groups.get(&pgid) {
            g.members.iter().copied().for_each(f);
        }
    }

    pub fn session_groups(&self, sid: Pid, f: &mut dyn FnMut(Pid)) {
        let mut at = self.sessions.get(&sid).map_or(0, |s| s.group_head);
        while at != 0 {
            f(at);
            at = self.groups.get(&at).map_or(0, |g| g.link.next);
        }
    }

    pub fn scope_members(&self, scope: ScopeId, f: &mut dyn FnMut(Pid)) {
        let mut at = self.scope(scope).map_or(0, |s| s.member_head);
        while at != 0 {
            f(at);
            at = self.entry(at).map_or(0, |e| e.member.next);
        }
    }

    pub fn nested_scopes(&self, scope: ScopeId, f: &mut dyn FnMut(ScopeId)) {
        let mut at = self.scope(scope).map_or(0, |s| s.nested_head);
        while at != 0 {
            f(at);
            at = self.scope(at).map_or(0, |s| s.link.next);
        }
    }
}
