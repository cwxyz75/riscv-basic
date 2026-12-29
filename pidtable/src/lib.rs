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
//! Every mutating operation that can allocate does so before it changes anything: a refusal leaves the table as it was. `exit`,
//! `cancel`, `reap` and `step` allocate nothing.
#![no_std]
#![forbid(unsafe_code)]

use core::cell::Cell;
use falloc::{FMap, FSet, NoMemory};

pub type Pid = u32;
/// PIDs are `1..PID_LIMIT`; they rise and wrap past the ones in use.
pub const PID_LIMIT: Pid = 1 << 22;
/// The deepest a scope may be (the root's depth is 0), Linux's limit for nested PID namespaces.
pub const MAX_DEPTH: usize = 32;
/// The first process: `init`, in the root scope.
pub const INIT: Pid = 1;
const SIGCHLD: u32 = 17;
const SIGKILL: u32 = 9;
const SIGSTOP: u32 = 19;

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
    pub const ALL: u16 = 15;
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
}

impl From<NoMemory> for Error {
    fn from(_: NoMemory) -> Error {
        Error::NoMemory
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Reserved,
    Running,
    Exited(i32),
}

/// What a signal sent to a process comes to (SGN7 applies them).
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
    autoreap: bool,
    /// Reaped (or to be) while its children were still being moved: it goes when they are.
    doomed: bool,
    child_head: Pid,
    sibling: Link<Pid>,
    group: Link<Pid>,
    member: Link<Pid>,
    /// The next entry whose children wait to be moved (`Table::orphaning`), and whether this one is on that queue.
    orphaning: Pid,
    queued: bool,
    /// Counted in its scopes' totals.
    bound: bool,
    data: T,
}

struct Group {
    sid: Pid,
    head: Pid,
    /// The session's other groups.
    link: Link<Pid>,
}

struct Session {
    group_head: Pid,
    /// Who the orphans of the session go to: the parent its leader had when the session was made, and which entry that was
    /// ([`Entry::serial`]: a number let go and given again is another process).
    starter: Pid,
    starter_serial: u64,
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

pub struct Table<T> {
    entries: FMap<Pid, Entry<T>>,
    groups: FMap<Pid, Group>,
    sessions: FMap<Pid, Session>,
    scopes: FMap<ScopeId, Scope>,
    next_pid: Pid,
    next_scope: ScopeId,
    orphaning: Pid,
    orphaning_tail: Pid,
    /// The next [`Entry::serial`].
    next_serial: u64,
    work: Cell<u64>,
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
    /// A table with `init` (PID 1) in the root scope, leading the first session.
    pub fn new(init: T) -> Result<Table<T>, Error> {
        let mut t = Table {
            entries: FMap::new(),
            groups: FMap::new(),
            sessions: FMap::new(),
            scopes: FMap::new(),
            next_pid: INIT + 1,
            next_scope: ROOT_SCOPE + 1,
            orphaning: 0,
            orphaning_tail: 0,
            next_serial: 1,
            work: Cell::new(0),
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
            },
        );
        let _ = t.groups.insert_reserved(
            INIT,
            Group {
                sid: INIT,
                head: INIT,
                link: Link::default(),
            },
        );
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
                autoreap: false,
                doomed: false,
                child_head: 0,
                sibling: Link::default(),
                group: Link::default(),
                member: Link::default(),
                orphaning: 0,
                queued: false,
                bound: true,
                data: init,
            },
        );
        Ok(t)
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
        if fl & !flags::ALL != 0 {
            return Err(Error::BadArgument);
        }
        let p = self.entry(parent).ok_or(Error::NoProcess)?;
        if matches!(p.state, State::Exited(_)) {
            return Err(Error::NoProcess);
        }
        let (mut pgid, mut sid, pscope) = (p.pgid, p.sid, p.scope);
        let fork = fl & flags::FORK != 0;
        let (caught, ignored, blocked) = (if fork { p.caught } else { 0 }, p.ignored, p.blocked);
        let s = self.scope(pscope).ok_or(Error::NoProcess)?;
        let (depth, mut ancestors) = (s.depth as usize, s.ancestors);
        let new_scope = fl & flags::NEW_SCOPE != 0;
        if new_scope && depth >= MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        let pid = self.free_pid()?;
        // every allocation, before anything is changed
        self.entries.reserve(1)?;
        if fl & flags::NEW_SESSION != 0 {
            self.sessions.reserve(1)?;
            self.groups.reserve(1)?;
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
        if fl & flags::NEW_SESSION != 0 {
            (pgid, sid) = (pid, pid);
            let starter_serial = self.entry(parent).map_or(0, |e| e.serial);
            let _ = self.sessions.insert_reserved(
                pid,
                Session {
                    group_head: pid,
                    starter: parent,
                    starter_serial,
                },
            );
            let _ = self.groups.insert_reserved(
                pid,
                Group {
                    sid: pid,
                    head: 0,
                    link: Link::default(),
                },
            );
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
                autoreap: fl & flags::AUTOREAP != 0,
                doomed: false,
                child_head: 0,
                sibling: Link::default(),
                group: Link::default(),
                member: Link::default(),
                orphaning: 0,
                queued: false,
                bound: false,
                data,
            },
        );
        self.link_child(parent, pid);
        let mut head = self.groups.get(&pgid).map_or(0, |g| g.head);
        push_front!(self.entries, head, pid, group);
        if let Some(g) = self.groups.get_mut(&pgid) {
            g.head = head;
        }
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

    /// The new process is made: the reservation is a running process.
    pub fn bind(&mut self, pid: Pid) -> Result<(), Error> {
        let e = self.entry_mut(pid).ok_or(Error::NoProcess)?;
        if e.state != State::Reserved {
            return Err(Error::BadArgument);
        }
        e.state = State::Running;
        e.bound = true;
        let scope = e.scope;
        self.count(scope, 1, 1, pid);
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

    /// The reservation was not used.
    pub fn cancel(&mut self, pid: Pid, released: &mut dyn FnMut(Pid, T)) {
        if self.entry(pid).is_some_and(|e| e.state == State::Reserved) {
            self.end(pid, None, released);
        }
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
        e.state = State::Exited(code.unwrap_or(0));
        let (scope, ppid, autoreap, has_children) =
            (e.scope, e.ppid, e.autoreap, e.child_head != 0);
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
        let ignored = self
            .entry(ppid)
            .is_some_and(|p| p.ignored & bit(SIGCHLD) != 0);
        // (an unused reservation is nobody's zombie)
        if code.is_none() || autoreap || ignored {
            self.release(pid, released);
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
        let Some(e) = self.entries.remove(&pid) else {
            return;
        };
        self.unlink_child(e.ppid, e.sibling);
        // its group, and with the last member the group, and with the last group the session
        if e.group.prev != 0 {
            if let Some(x) = self.entry_mut(e.group.prev) {
                x.group.next = e.group.next;
            }
        } else if let Some(g) = self.groups.get_mut(&e.pgid) {
            g.head = e.group.next;
        }
        if e.group.next != 0 {
            if let Some(x) = self.entry_mut(e.group.next) {
                x.group.prev = e.group.prev;
            }
        }
        if self.groups.get(&e.pgid).is_some_and(|g| g.head == 0) {
            if let Some(g) = self.groups.remove(&e.pgid) {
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
                    self.sessions.remove(&g.sid);
                }
            }
        }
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
        self.orphaning != 0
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
            let Some(c) = self.entry_mut(child) else {
                break;
            };
            let (link, exited) = (c.sibling, matches!(c.state, State::Exited(_)));
            c.ppid = heir;
            c.autoreap = true;
            self.unlink_child(dead, link);
            self.link_child(heir, child);
            // (nobody waits for an orphan until SGN7: one that has ended goes now)
            if exited {
                self.release(child, released);
            }
        }
        self.orphaning != 0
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
        e.caught = caught & !never;
        e.ignored = ignored & !never;
        e.blocked = blocked & !never;
        Ok(())
    }

    /// `caller` sends `sig` (0: only asks) to `target`.
    pub fn signal(&mut self, caller: Pid, target: Pid, sig: u32) -> Result<Disposition, Error> {
        if sig > 64 {
            return Err(Error::BadArgument);
        }
        if !self.sees(caller, target) {
            return Err(Error::NoProcess);
        }
        let e = self.entry_mut(target).ok_or(Error::NoProcess)?;
        if sig == 0 {
            return Ok(Disposition::Exists);
        }
        let b = bit(sig);
        // (not bound yet: nothing is there to act on, so whatever is not ignored is kept for it, SIGKILL too)
        if e.state == State::Reserved && e.ignored & b == 0 {
            e.pending |= b;
            return Ok(Disposition::Kept);
        }
        Ok(
            if sig == SIGKILL || sig == SIGSTOP || matches!(e.state, State::Exited(_)) {
                Disposition::Default
            } else if (e.caught | e.blocked) & b != 0 {
                e.pending |= b;
                Disposition::Kept
            } else if e.ignored & b != 0 {
                Disposition::Ignored
            } else {
                Disposition::Default
            },
        )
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
        let mut at = self.groups.get(&pgid).map_or(0, |g| g.head);
        while at != 0 {
            f(at);
            at = self.entry(at).map_or(0, |e| e.group.next);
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
