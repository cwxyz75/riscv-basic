//! Starting programs from C (UV8, OD118). A program the shell started with a spawn grant holds a channel to the shell
//! (`Role::ServiceSpawn`, `proto::spawn`); with it `posix_spawn`, `execve` and `vfork` work, and `waitpid` and `kill` act on the
//! children it started. Without the grant they fail with `ENOSYS`, as before.
//!
//! There is no `fork` and no address-space replacement here. `execve` is "start the program, wait for it, exit with its status",
//! except in the child of a `vfork`: the child runs in the caller until its first `execve` (or `_exit`), and that call returns
//! to the caller of `vfork` with the new program's pid (a `longjmp` to where `vfork` was called), which is what the caller of a
//! real `vfork` sees. The child must not return from the function that called `vfork`, change locals other than the pid, or
//! call anything but `exec*` and `_exit` (the same rules as POSIX). One `vfork` at a time per process, and the child must be the only thread to call `exec*` or `_exit` meanwhile.

use crate::errno;
use crate::fd::{Entry, Passing, Spawned};
use crate::setjmp::{JmpBuf, JMP_BUF_WORDS};
use crate::sync::Mutex;
use crate::thread::PiLock;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_void, CStr};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use proto::file::status as ps;
use rt::abi::rights::Rights;
use rt::abi::signals;
use rt::sync::Semaphore;
use rt::sys;
use waitcore::wake::Say;

static SPAWN_CH: AtomicU64 = AtomicU64::new(0);
/// Transaction numbers for requests.
static NEXT_TX: AtomicU32 = AtomicU32::new(1);
/// Where there is no process server (the kernel tests' programs): numbers for the children that ended before they began, above every
/// PID a server gives.
static NEXT_PSEUDO: AtomicU32 = AtomicU32::new(proto::pid::PID_LIMIT);

/// Install the spawn channel (start-up); 0 means the program holds no grant.
pub fn init(ch: u64) {
    SPAWN_CH.store(ch, Ordering::Relaxed);
}

/// What a child has said of itself that no wait has taken: stopped, or gone on.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Stop {
    #[default]
    Running,
    /// By signal `sig`; `told`: a wait has reported it.
    Stopped {
        sig: u8,
        told: bool,
    },
    Continued,
}

/// A place in one of the lists the children are on. They are linked through the records, so that the thread that hears of a child (the
/// signal thread among them, which uses no heap) allocates and frees nothing.
#[derive(Clone, Copy, Default)]
struct Link {
    prev: u64,
    next: u64,
}

#[derive(Clone, Copy, Default)]
struct List {
    head: u64,
    tail: u64,
}

/// The lists: those over and not waited for; those with a stop or a going on to tell; those let go, to be freed by a program's thread.
#[derive(Clone, Copy)]
enum On {
    Done,
    Held,
    Gone,
}

struct Child {
    pid: c_int,
    /// The process handle, or 0 once the child is known to be over, for one that ended before it began (a `vfork` child whose `exec`
    /// failed), and for one the shell is still starting.
    h: u64,
    /// The koid of the process (0 for one that never ran): what a `pidfd` names it by (DSC5).
    koid: u64,
    /// Its process group, as this process knows it.
    pgrp: c_int,
    done: Option<i32>,
    /// The bind token of a made-up number's reservation (SGN6; 0: none): held while the child is known, so that the process server
    /// gives the number to no other process meanwhile.
    held: u64,
    stop: Stop,
    /// The number of the last stop or going on heard of (the server's count; 0: none).
    turn: u32,
    /// Had from the server's list (an `exec`'s program): what is then read of the same is its news.
    unheard: bool,
    /// What the server has not been told of it: a stop or going on waited for, or that it ended without ever being a process.
    untold_mark: bool,
    local: bool,
    /// On the list of those over, or of those let go.
    over: Link,
    /// On the list of those with a stop or a going on to tell.
    told: Link,
    listed: bool,
    gone: bool,
}

/// A thread asleep in a wait for a child: what it waits for and how it is woken. The word it sleeps on is in its control block, which
/// lasts as long as the thread; an entry is gone before that ([`abandon_waits`]).
struct Waiter {
    /// Which wait this is (a thread may be in several, one in a handler run inside another).
    id: u64,
    ask: Ask,
    thread: *const rt::tls::SignalState,
    /// It may sleep where only an interrupt wakes it (on the connection, or on the children's handles).
    interrupted: bool,
}

/// The children, by a number of their own (the order they were started in: a pid of the server's and a made-up one are numbers of two
/// sources), with what `waitpid` looks for kept aside, so that no call visits every child.
struct Children {
    all: BTreeMap<u64, Child>,
    by_pid: BTreeSet<(c_int, u64)>,
    /// The children not let go, by process group (`waitpid(-pgrp)` asks whether there is one).
    by_group: BTreeSet<(c_int, u64)>,
    /// The children by the koid of their process (DSC5): `waitid(P_PIDFD)` and `pidfd_send_signal` find the child a pidfd names without a walk.
    by_koid: BTreeMap<u64, u64>,
    done: List,
    held: List,
    gone: List,
    /// How many are on `gone`.
    let_go: usize,
    waiters: Vec<Waiter>,
}

// SAFETY: a waiter's pointers are to the stack and the control block of a thread that is in its wait: it takes them off the list, under
// the lock these are used under, before it leaves.
unsafe impl Send for Children {}

impl Children {
    const fn new() -> Self {
        Children {
            all: BTreeMap::new(),
            by_pid: BTreeSet::new(),
            by_group: BTreeSet::new(),
            by_koid: BTreeMap::new(),
            done: List { head: 0, tail: 0 },
            held: List { head: 0, tail: 0 },
            gone: List { head: 0, tail: 0 },
            let_go: 0,
            waiters: Vec::new(),
        }
    }

    fn insert(&mut self, pid: c_int, h: u64, koid: u64, done: Option<i32>, held: u64) -> u64 {
        // (under the table's lock, so that who reads it and then takes the lock finds every child below it)
        let serial = NEXT_SERIAL.fetch_add(1, Ordering::SeqCst);
        self.all.insert(
            serial,
            Child {
                pid,
                h,
                koid,
                pgrp: crate::pids::pgrp() as c_int,
                done,
                held,
                stop: Stop::Running,
                turn: 0,
                unheard: false,
                untold_mark: false,
                local: false,
                over: Link::default(),
                told: Link::default(),
                listed: false,
                gone: false,
            },
        );
        self.by_pid.insert((pid, serial));
        self.by_group.insert((crate::pids::pgrp() as c_int, serial));
        if koid != 0 {
            self.by_koid.insert(koid, serial);
        }
        serial
    }

    fn list(&mut self, on: On) -> &mut List {
        match on {
            On::Done => &mut self.done,
            On::Held => &mut self.held,
            On::Gone => &mut self.gone,
        }
    }

    fn link(&mut self, on: On, serial: u64) -> Option<&mut Link> {
        let c = self.all.get_mut(&serial)?;
        Some(match on {
            On::Done | On::Gone => &mut c.over,
            On::Held => &mut c.told,
        })
    }

    /// The one after `serial` on a list (0: none).
    fn next(&self, on: On, serial: u64) -> u64 {
        self.all.get(&serial).map_or(0, |c| match on {
            On::Done | On::Gone => c.over.next,
            On::Held => c.told.next,
        })
    }

    fn push(&mut self, on: On, serial: u64) {
        let tail = self.list(on).tail;
        if let Some(l) = self.link(on, serial) {
            *l = Link {
                prev: tail,
                next: 0,
            };
        }
        if tail == 0 {
            self.list(on).head = serial;
        } else if let Some(l) = self.link(on, tail) {
            l.next = serial;
        }
        self.list(on).tail = serial;
    }

    fn unlink(&mut self, on: On, serial: u64) {
        let Some(l) = self.link(on, serial).map(core::mem::take) else {
            return;
        };
        if l.prev == 0 {
            self.list(on).head = l.next;
        } else if let Some(p) = self.link(on, l.prev) {
            p.next = l.next;
        }
        if l.next == 0 {
            self.list(on).tail = l.prev;
        } else if let Some(n) = self.link(on, l.next) {
            n.prev = l.prev;
        }
    }

    fn tell(&mut self, serial: u64) {
        if self.all.get(&serial).is_some_and(|c| !c.listed) {
            self.push(On::Held, serial);
            if let Some(c) = self.all.get_mut(&serial) {
                c.listed = true;
            }
        }
    }

    fn untell(&mut self, serial: u64) {
        if self.all.get(&serial).is_some_and(|c| c.listed) {
            self.unlink(On::Held, serial);
            if let Some(c) = self.all.get_mut(&serial) {
                c.listed = false;
            }
        }
    }

    /// The children with `pid` (one of the server's and a made-up one may be the same number).
    fn with(&self, pid: c_int) -> impl Iterator<Item = u64> + '_ {
        self.by_pid
            .range((pid, 0)..=(pid, u64::MAX))
            .map(|&(_, s)| s)
            .filter(|s| self.all.get(s).is_some_and(|c| !c.gone))
    }

    /// The child a signal to `pid` is for: one that still runs, if there is one.
    fn of(&self, pid: c_int) -> Option<u64> {
        self.with(pid)
            .find(|s| self.all.get(s).is_some_and(|c| c.done.is_none()))
            .or_else(|| self.with(pid).next())
    }

    /// The one of `pid` that has not ended: the one the server speaks of.
    fn living(&self, pid: c_int) -> Option<u64> {
        self.with(pid)
            .find(|s| self.all.get(s).is_some_and(|c| c.done.is_none()))
    }

    fn remove(&mut self, serial: u64) -> Option<Child> {
        self.untell(serial);
        match self.all.get(&serial) {
            Some(c) if c.gone => {
                self.unlink(On::Gone, serial);
                self.let_go -= 1;
            }
            Some(c) if c.done.is_some() => self.unlink(On::Done, serial),
            Some(_) => {}
            None => return None,
        }
        let c = self.all.remove(&serial)?;
        self.by_pid.remove(&(c.pid, serial));
        self.by_group.remove(&(c.pgrp, serial));
        if c.koid != 0 && self.by_koid.get(&c.koid) == Some(&serial) {
            self.by_koid.remove(&c.koid);
        }
        for h in [c.h, c.held] {
            if h != 0 {
                sys::handle_close(h);
            }
        }
        Some(c)
    }

    /// Free what was let go (by a program's thread: the one that let go used no heap).
    fn purge(&mut self) {
        while self.gone.head != 0 {
            let s = self.gone.head;
            if self.remove(s).is_none() {
                return;
            }
        }
    }

    /// Child `serial` has ended with `code`: kept for `waitpid`, unless `SIGCHLD` is ignored. `released`: the server holds no entry.
    fn over(&mut self, serial: u64, code: i32, released: bool) {
        self.untell(serial);
        let Some(c) = self.all.get_mut(&serial) else {
            return;
        };
        c.done = Some(code);
        c.stop = Stop::Running;
        if c.h != 0 {
            sys::handle_close(c.h);
            c.h = 0;
        }
        let from = exit_sender(c.pid, code);
        self.push(On::Done, serial);
        self.ended_unwaited(serial, from, released);
    }

    /// Raise `SIGCHLD` for child `serial`, on the list of those over: one that nothing is to wait for is let go.
    fn ended_unwaited(&mut self, serial: u64, from: crate::sig::Sender, released: bool) {
        let Some((pid, koid)) = self.all.get(&serial).map(|c| (c.pid, c.koid)) else {
            return;
        };
        if !crate::sig::child_ended(from) {
            self.unlink(On::Done, serial);
            if let Some(c) = self.all.get_mut(&serial) {
                c.gone = true;
                let pgrp = c.pgrp;
                self.by_group.remove(&(pgrp, serial));
            }
            self.push(On::Gone, serial);
            self.let_go += 1;
            if !released {
                forget_pid(pid, koid);
            }
        }
    }

    fn selects(&self, c: &Child, sel: Sel) -> bool {
        !c.gone
            && match sel {
                Sel::Any => true,
                Sel::Pid(p) => c.pid == p,
                Sel::Group(g) => c.pgrp == g,
                Sel::Koid(k) => c.koid == k,
            }
    }

    /// Whether there is any child of `sel`.
    fn has(&self, sel: Sel) -> bool {
        match sel {
            Sel::Any => self.all.len() > self.let_go,
            Sel::Pid(p) => self.with(p).next().is_some(),
            Sel::Koid(k) => self.by_koid.contains_key(&k),
            Sel::Group(g) => self.by_group.range((g, 0)..=(g, u64::MAX)).next().is_some(),
        }
    }

    /// Look for a child that `ask` has something to say about, and with `take` take it (`waitpid(pid, _, options)` is `exited`, not
    /// `nowait`). The ended and the stopped ones are kept aside, so no look visits the running ones.
    fn look(&mut self, ask: Ask, take: bool) -> Look {
        let Ask {
            sel,
            options,
            exited,
            nowait,
        } = ask;
        let take = take && !nowait;
        if !self.has(sel) {
            return Look::None;
        }
        if exited {
            let over = match sel {
                Sel::Pid(p) => self
                    .with(p)
                    .find(|s| self.all.get(s).is_some_and(|c| c.done.is_some())),
                Sel::Koid(k) => self
                    .by_koid
                    .get(&k)
                    .copied()
                    .filter(|s| self.all.get(s).is_some_and(|c| c.done.is_some())),
                Sel::Any | Sel::Group(_) => {
                    let mut s = self.done.head;
                    while s != 0 && !self.all.get(&s).is_some_and(|c| self.selects(c, sel)) {
                        s = self.next(On::Done, s);
                    }
                    (s != 0).then_some(s)
                }
            };
            if let Some(serial) = over {
                if let Some(c) = self.all.get(&serial) {
                    let found = Look::Found(c.pid, wait_status(c.done.unwrap_or(0)));
                    if take {
                        let (pid, koid) = (c.pid, c.koid);
                        self.remove(serial);
                        forget_pid(pid, koid);
                    }
                    return found;
                }
            }
        }
        // a stop is reported once to `WUNTRACED`, and the going on after it once to `WCONTINUED`
        let mut s = self.held.head;
        while s != 0 {
            let next = self.next(On::Held, s);
            if let Some(c) = self.all.get(&s).filter(|c| self.selects(c, sel)) {
                let report = match c.stop {
                    Stop::Stopped { sig, told: false } if options & WUNTRACED != 0 => Some((
                        c.pid,
                        (c_int::from(sig) << 8) | 0x7f,
                        Stop::Stopped { sig, told: true },
                    )),
                    Stop::Continued if options & WCONTINUED != 0 => {
                        Some((c.pid, 0xffff, Stop::Running))
                    }
                    _ => None,
                };
                if let Some((pid, status, after)) = report {
                    if take {
                        self.untell(s);
                        if let Some(c) = self.all.get_mut(&s) {
                            c.stop = after;
                        }
                    }
                    return Look::Found(pid, status);
                }
            }
            s = next;
        }
        Look::Wait
    }

    /// Wake the waiters something has happened for (`waitcore::wake`, which its model checks).
    fn wake(&mut self) {
        let mut waiters = core::mem::take(&mut self.waiters);
        waitcore::wake::wake(
            &mut waiters,
            |w| match self.look(w.ask, false) {
                Look::Wait => Say::Wait,
                Look::None => Say::None,
                Look::Found(..) => Say::Found {
                    takes: !w.ask.nowait,
                },
            },
            |w| rouse(&w),
        );
        self.waiters = waiters;
    }
}

/// Wake the thread of a waiter. Under the list's lock.
fn rouse(w: &Waiter) {
    // SAFETY: an entry is on the list only while its thread lives, and this is under the list's lock.
    let Some(t) = (unsafe { w.thread.as_ref() }) else {
        return;
    };
    t.child_word.fetch_add(1, Ordering::SeqCst);
    sys::futex_wake(t.child_word.as_ptr(), u32::MAX);
    if w.interrupted {
        t.poke.swap(1, Ordering::SeqCst);
        crate::sigsend::kick(t, false);
    }
}

/// What the server holds for this process could not be asked for: every wait for a child looks again, and answers `ENOMEM` if it has
/// nothing.
pub(crate) fn refused() {
    CHILDREN.lock().waiters.iter().for_each(rouse);
}

/// Guards the table of children. One per process; taken where a child is started, heard of, signalled or waited for. A signal check
/// does not take it. Order: after `reactor`'s `DRAIN`, before `sig`'s `VFORK_SAVED` and `TABLE`.
static CHILDREN: Mutex<Children> = Mutex::new(Children::new());
/// The next child's number: never given twice, read with no lock.
static NEXT_SERIAL: AtomicU64 = AtomicU64::new(1);

/// `fork` holds the table over the copy of the memory: the signal thread takes it.
pub(crate) fn fork_lock() -> impl Sized {
    CHILDREN.lock()
}

/// In a `fork` child: let go of it.
pub(crate) fn fork_child_unlock() {
    // SAFETY: the calling thread is the copy of the one that holds it (its guard is the parent's and is never dropped here).
    unsafe { CHILDREN.force_unlock() };
}

/// An `exec` in place: a second thread's waits for it to fail (the process ends if it succeeds). Lent the waiter's priority. Only
/// `exec_in_place` takes it, with no other lock of the library held, and holds it while it takes `reactor`'s `DRAIN` and
/// [`CHILDREN`]. One per process, taken once per `exec`.
static EXECS: PiLock = PiLock::new();

/// This process is an `exec`'s program and has yet to have its PID's children of the server.
static OWED: AtomicBool = AtomicBool::new(false);

pub(crate) fn owe_children() {
    OWED.store(true, Ordering::SeqCst);
}

pub(crate) fn children_owed() -> bool {
    OWED.load(Ordering::SeqCst)
}

/// Have the children from the server, if they are owed: a page a call, each repeatable. False: refused, and they are still owed. Under
/// `reactor`'s `DRAIN`, on a thread of the program's (it uses the heap). The server lists those made before the `exec`, so no start of
/// this program's meets the walk.
pub(crate) fn take_children(pidd: u64) -> bool {
    if !children_owed() {
        return true;
    }
    // (a child waited for whose `REAP` was refused would be listed again: told first, and left out if it still is not)
    flush_unreaped(pidd);
    let mut cursor = 0;
    loop {
        match rt::pid::children(pidd, cursor, &mut |r| listed_child(&mut CHILDREN.lock(), r)) {
            Ok(0) => break,
            Ok(next) => cursor = next,
            Err(_) => return false,
        }
    }
    OWED.store(false, Ordering::SeqCst);
    crate::reactor::ring();
    true
}

/// A child of the server's list. (One already known was had by a walk that was refused part way, or was answered twice.)
fn listed_child(g: &mut Children, r: proto::pid::child::Record) {
    use proto::pid::child;
    let pid = r.pid as c_int;
    let waited = |s: &AtomicU64| {
        let word = s.load(Ordering::SeqCst);
        word != 0 && word as u32 & (proto::pid::PID_LIMIT - 1) == r.pid
    };
    // (those let go and not yet freed among them)
    let mut had = g.by_pid.range((pid, 0)..=(pid, u64::MAX));
    if had.any(|&(_, s)| g.all.get(&s).is_some_and(|c| !c.local)) || UNREAPED.iter().any(waited) {
        return;
    }
    let done = (r.state == child::ENDED).then_some(r.code);
    let serial = g.insert(pid, 0, r.koid, done, 0);
    let pgrp = r.pgrp as c_int;
    let was = g.all.get_mut(&serial).map(|c| {
        (c.turn, c.unheard) = (r.turn, true);
        c.stop = match r.state {
            child::STOPPED => Stop::Stopped {
                sig: r.sig,
                told: r.told,
            },
            child::CONTINUED => Stop::Continued,
            _ => Stop::Running,
        };
        core::mem::replace(&mut c.pgrp, pgrp)
    });
    if let Some(was) = was {
        g.by_group.remove(&(was, serial));
        g.by_group.insert((pgrp, serial));
    }
    match r.state {
        child::ENDED => g.push(On::Done, serial),
        child::STOPPED | child::CONTINUED => g.tell(serial),
        _ => {}
    }
}

/// The number the next child will have.
pub fn next_child() -> u64 {
    NEXT_SERIAL.load(Ordering::SeqCst)
}

/// Call `f` with the number and process handle of every child from number `from` on that has not ended. Under the table's lock,
/// so that no handle goes while it is bound.
pub fn running_children(from: u64, mut f: impl FnMut(u64, u64)) {
    for (&serial, c) in CHILDREN.lock().all.range(from..) {
        if c.h != 0 {
            f(serial, c.h);
        }
    }
}

pub fn has_children() -> bool {
    let g = CHILDREN.lock();
    g.has(Sel::Any)
}

/// The server says child `pid` has ended. One this process does not know is an orphan it has adopted: nothing waits for it here.
pub fn child_exited(pid: u32, code: i32, released: bool, koid: u64) {
    let mut g = CHILDREN.lock();
    let pid = pid as c_int;
    match g.living(pid) {
        Some(serial) => {
            g.over(serial, code, released);
            g.wake();
        }
        None => {
            // (one the list said had ended, before this was read: its `SIGCHLD` is still to be raised)
            let listed = g
                .with(pid)
                .find(|s| g.all.get(s).is_some_and(|c| c.unheard && c.done.is_some()));
            match listed {
                Some(serial) => {
                    if let Some(c) = g.all.get_mut(&serial) {
                        c.unheard = false;
                    }
                    // (it is on the list of those over already)
                    g.ended_unwaited(serial, exit_sender(pid, code), released);
                    g.wake();
                }
                // (perhaps one the list has not given yet: its `SIGCHLD` is now or never)
                None if children_owed() => {
                    crate::sig::child_ended(exit_sender(pid, code));
                }
                None if !released => forget_pid(pid, koid),
                None => {}
            }
        }
    }
}

/// A stop (`Some(sig)`) or a going on of child `serial`, number `turn` of its (0: no server numbers them).
fn heard_stop(g: &mut Children, serial: u64, sig: Option<u8>, turn: u32) {
    let Some(c) = g.all.get_mut(&serial) else {
        return;
    };
    let pid = c.pid;
    let raise = |sig: Option<u8>| {
        let (why, status) = sig.map_or((CLD_CONTINUED, SIGCONT), |s| (CLD_STOPPED, s));
        crate::sig::child_stopped_or_continued(child_sender(pid, why, status));
    };
    if turn != 0 && turn <= c.turn {
        // (the list was as new as this, or newer)
        if turn == c.turn && core::mem::take(&mut c.unheard) {
            raise(sig);
        }
        return;
    }
    c.stop = match (sig, c.stop) {
        (Some(sig), Stop::Running | Stop::Continued) => Stop::Stopped { sig, told: false },
        // (a number gone by: it went on and was stopped again, and only the stop was written)
        (Some(sig), Stop::Stopped { .. }) if turn != 0 => Stop::Stopped { sig, told: false },
        (None, Stop::Stopped { .. }) => Stop::Continued,
        (None, Stop::Running | Stop::Continued) if turn != 0 => Stop::Continued,
        _ => return,
    };
    (c.turn, c.unheard, c.untold_mark) = (turn, false, false);
    g.tell(serial);
    raise(sig);
    g.wake();
}

/// The server says child `pid` was stopped by `sig`.
pub fn child_stopped(pid: u32, sig: u8, turn: u32) {
    let mut g = CHILDREN.lock();
    match g.living(pid as c_int) {
        Some(serial) => heard_stop(&mut g, serial, Some(sig), turn),
        None if children_owed() => {
            crate::sig::child_stopped_or_continued(child_sender(pid as c_int, CLD_STOPPED, sig));
        }
        None => {}
    }
}

/// And that it has gone on.
pub fn child_continued(pid: u32, turn: u32) {
    let mut g = CHILDREN.lock();
    match g.living(pid as c_int) {
        Some(serial) => heard_stop(&mut g, serial, None, turn),
        None if children_owed() => {
            let from = child_sender(pid as c_int, CLD_CONTINUED, SIGCONT);
            crate::sig::child_stopped_or_continued(from);
        }
        None => {}
    }
}

/// And that a child the list said was to be made was not: there is none.
pub fn child_gone(pid: u32) {
    let mut g = CHILDREN.lock();
    if let Some(serial) = g
        .living(pid as c_int)
        .filter(|s| g.all.get(s).is_some_and(|c| c.h == 0 && c.koid == 0))
    {
        g.remove(serial);
        g.wake();
    }
}

/// And that it is in process group `pgrp` now.
pub fn child_moved(pid: u32, pgrp: u32) {
    let mut g = CHILDREN.lock();
    if let Some(serial) = g.living(pid as c_int) {
        let mut old = None;
        if let Some(c) = g.all.get_mut(&serial).filter(|c| !c.gone) {
            old = Some(core::mem::replace(&mut c.pgrp, pgrp as c_int));
        }
        if let Some(old) = old {
            g.by_group.remove(&(old, serial));
            g.by_group.insert((pgrp as c_int, serial));
        }
        g.wake();
    }
}

/// **No process server**: look at child `serial` by its handle.
fn look_at(g: &mut Children, serial: u64) -> bool {
    let Some(c) = g.all.get(&serial).filter(|c| c.h != 0) else {
        return false;
    };
    let (h, stopped) = (c.h, matches!(c.stop, Stop::Stopped { .. }));
    let word = sys::object_signals(h).a1 as u32;
    if word & signals::TERMINATED != 0 {
        let code = sys::process_exit_code(h).a1 as i64 as i32;
        g.over(serial, code, true);
        g.wake();
    } else if word & signals::STOPPED != 0 && !stopped {
        heard_stop(g, serial, Some(crate::sig::SIGSTOP as u8), 0);
    } else if word & signals::RESUMED != 0 && stopped {
        heard_stop(g, serial, None, 0);
    } else {
        return false;
    }
    true
}

/// No process server: what a port heard of child `serial`.
pub fn scan_child(serial: u64) {
    let heard = look_at(&mut CHILDREN.lock(), serial);
    if heard {
        crate::reactor::changed();
    }
}

/// No process server: look at every child that runs (a test's program has a few).
pub(crate) fn scan_all() {
    let mut heard = false;
    let mut g = CHILDREN.lock();
    let mut at = 0;
    while let Some(&serial) = g.all.range(at..).next().map(|(k, _)| k) {
        heard |= look_at(&mut g, serial);
        at = serial + 1;
    }
    drop(g);
    // (a `sigwait` for `SIGCHLD` whose binding went with the child's handle hears of it here)
    if heard {
        crate::reactor::changed();
    }
}

/// [`scan_all`] for a signal check: only with a handler of `SIGCHLD` for it to run.
pub fn scan_if_caught() {
    if crate::sig::child_caught() && !in_vfork_child() {
        scan_all();
    }
}

/// No process server: bind every child that runs on `port`, for what it has next to say. False: there is no room.
pub(crate) fn bind_children(port: u64, key: u64) -> bool {
    let mut ok = true;
    // (a port takes one binding a key: each child has its own, from `key` up)
    for (n, c) in (0u64..).zip(CHILDREN.lock().all.values().filter(|c| c.h != 0)) {
        let other = if matches!(c.stop, Stop::Stopped { .. }) {
            signals::RESUMED
        } else {
            signals::STOPPED
        };
        ok &= sys::port_bind(port, c.h, signals::TERMINATED | other, key + n).status == 0;
    }
    ok
}

const CLD_EXITED: i8 = 1;
const CLD_KILLED: i8 = 2;
const CLD_STOPPED: i8 = 5;
const CLD_CONTINUED: i8 = 6;
const SIGCONT: u8 = 18;

/// What `SIGCHLD` says of the child `pid` that ended with `code`.
fn exit_sender(pid: c_int, code: i32) -> crate::sig::Sender {
    let status = wait_status(code);
    let (why, status) = if status & 0x7f == 0 {
        (CLD_EXITED, status >> 8)
    } else {
        (CLD_KILLED, status & 0x7f)
    };
    child_sender(pid, why, status as u8)
}

/// What `SIGCHLD` says of the child `pid`.
fn child_sender(pid: c_int, code: i8, status: u8) -> crate::sig::Sender {
    crate::sig::Sender {
        pid: pid as u32,
        code,
        status,
        value: 0,
    }
}

/// A child the shell is about to be asked to start, under the PID reserved for it: what the server says of it before the answer comes
/// finds it here.
fn expect(pid: c_int) {
    let mut g = CHILDREN.lock();
    g.purge();
    g.insert(pid, 0, 0, None, 0);
}

/// The start failed.
fn expect_not(pid: c_int) {
    let mut g = CHILDREN.lock();
    if let Some(serial) = g
        .living(pid)
        .filter(|s| g.all.get(s).is_some_and(|c| c.h == 0))
    {
        g.remove(serial);
        g.wake();
    }
}

/// Take a child this process has just started, by its process handle `h` and pid `pid` (0: one is made up): its pid and number. A
/// `fork` parent holds its child like a program it started: `waitpid`, `kill` and `SIGCHLD` see it.
pub fn adopt_child(pid: c_int, h: u64) -> (c_int, u64) {
    let (pid, held) = if pid != 0 { (pid, 0) } else { pseudo_pid() };
    // (the koid is asked before the lock is taken: a system call is not made under it for this)
    let koid = sys::koids(h).a1 as u64;
    let serial = {
        let mut g = CHILDREN.lock();
        g.purge();
        let expected = g
            .with(pid)
            .find(|s| g.all.get(s).is_some_and(|c| c.h == 0 && c.koid == 0));
        match expected {
            Some(serial) => {
                let ended = g.all.get_mut(&serial).is_some_and(|c| {
                    c.koid = koid;
                    if c.done.is_none() {
                        c.h = h;
                    }
                    c.done.is_some()
                });
                g.by_koid.insert(koid, serial);
                if ended {
                    sys::handle_close(h);
                }
                serial
            }
            None => g.insert(pid, h, koid, None, held),
        }
    };
    // (a thread asleep in a `poll` or an `epoll_wait` binds the new child too)
    crate::reactor::ring();
    (pid, serial)
}

/// A `fork` that failed after its child was taken: the child is off the table and its process handle is the caller's again, to end
/// it with (0: it is over already, and the handle closed).
pub(crate) fn take_back_child(serial: u64) -> u64 {
    let mut g = CHILDREN.lock();
    let h = g
        .all
        .get_mut(&serial)
        .map_or(0, |c| core::mem::take(&mut c.h));
    g.remove(serial);
    // (a thread may wait for a child while the `fork` waits to hear of this one)
    g.wake();
    h
}

/// The children waited for that the server could not be told of (it refused the write and the call), to be told with the next: each a
/// PID and the koid of its process ([`unreaped`]), so that a later telling cannot free another process given the number since.
static UNREAPED: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
const PID_BITS: u32 = proto::pid::PID_LIMIT.trailing_zeros();

/// A PID and a koid in one word. (A koid that does not fit, after 2^42 objects, is left out: the PID alone then names it.)
fn unreaped(pid: u32, koid: u64) -> u64 {
    let koid = if koid >> (64 - PID_BITS) == 0 {
        koid
    } else {
        0
    };
    koid << PID_BITS | u64::from(pid)
}

/// A child has been waited for (or will not be): the process server lets go of its entry.
pub(crate) fn forget_pid(pid: c_int, koid: u64) {
    let pidd = crate::pids::conn();
    if pidd == 0 {
        return;
    }
    flush_unreaped(pidd);
    tell_reaped(pidd, unreaped(pid as u32, koid));
}

/// Tell the server of the children waited for that it could not be told of.
fn flush_unreaped(pidd: u64) {
    for slot in &UNREAPED {
        let word = slot.swap(0, Ordering::SeqCst);
        if word != 0 {
            tell_reaped(pidd, word);
        }
    }
}

fn tell_reaped(pidd: u64, word: u64) {
    let pid = (word as u32) & (proto::pid::PID_LIMIT - 1);
    if !rt::pid::reap(pidd, pid, word >> PID_BITS) {
        keep_unreaped(word);
    }
}

/// (With all 16 taken the server is refusing everything: the entry stays until this process ends.)
fn keep_unreaped(word: u64) {
    let _ = UNREAPED.iter().any(|s| {
        s.compare_exchange(0, word, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    });
}

/// The server is told what it has not been told of the children, so that the next program has it of the server: stops and goings on
/// waited for, and children that ended without ever being a process. False: it refuses, and this program keeps them.
fn tell_untold(pidd: u64) -> bool {
    // (a list made under the lock and told outside it)
    let mut marks = Vec::new();
    {
        let g = CHILDREN.lock();
        // (one let go is nobody's to wait for: there is nothing to tell of it)
        for (&serial, c) in g
            .all
            .iter()
            .filter(|(_, c)| !c.gone && (c.untold_mark || c.local))
        {
            if marks.try_reserve(1).is_err() {
                return false;
            }
            let code = c.local.then(|| c.done.unwrap_or(0));
            marks.push((serial, c.pid as u32, c.turn, code, c.held));
        }
    }
    for (serial, pid, turn, code, held) in marks {
        let told = match code {
            // (with no reservation the server has no such number to put it under)
            Some(code) => held != 0 && rt::pid::ended(pidd, pid, code).is_ok(),
            None => rt::pid::took(pidd, pid, turn),
        };
        let mut g = CHILDREN.lock();
        let Some(c) = g.all.get_mut(&serial) else {
            // (a wait took it meanwhile: its `REAP` may have met the entry still reserved, so it is told again)
            drop(g);
            if told && code.is_some() {
                tell_reaped(pidd, unreaped(pid, 0));
            }
            continue;
        };
        if !told {
            return false;
        }
        (c.untold_mark, c.local) = (false, false);
        if c.held != 0 {
            sys::handle_close(core::mem::take(&mut c.held));
        }
    }
    true
}

/// A wait has taken the stop or going on of the child `serial`: the server is told, or told at the next `exec`.
fn mark_taken(serial: u64, pid: c_int, turn: u32) {
    let pidd = crate::pids::conn();
    if pidd == 0 || turn == 0 || rt::pid::took(pidd, pid as u32, turn) {
        return;
    }
    if let Some(c) = CHILDREN
        .lock()
        .all
        .get_mut(&serial)
        .filter(|c| c.turn == turn)
    {
        c.untold_mark = true;
    }
}

/// The number of a child that never ran, and what holds it (0: nothing): a reservation of the process server's, so that no other
/// process has it while the child is known.
fn pseudo_pid() -> (c_int, u64) {
    let pidd = crate::pids::conn();
    if pidd != 0 {
        // (a server that cannot give one now: a number made up here, as without a server)
        if let Ok(mut r) = rt::pid::reserve(pidd, 0) {
            return (r.pid as c_int, r.take_token());
        }
    }
    (NEXT_PSEUDO.fetch_add(1, Ordering::Relaxed) as c_int, 0)
}

/// A child that was over before it began (a `vfork` child that ended without starting a program): its pid.
fn ended_child(code: i32) -> c_int {
    let (pid, mut held) = pseudo_pid();
    // (the server is told, so that an `exec`'s program has it too; refused: the reservation keeps the number)
    let pidd = crate::pids::conn();
    let told = pidd != 0 && held != 0 && rt::pid::ended(pidd, pid as u32, code).is_ok();
    if told {
        sys::handle_close(core::mem::take(&mut held));
    }
    {
        let mut g = CHILDREN.lock();
        g.purge();
        let serial = g.insert(pid, 0, 0, None, held);
        if let Some(c) = g.all.get_mut(&serial) {
            c.local = pidd != 0 && !told;
        }
        g.over(serial, code, !told);
        g.wake();
    }
    crate::reactor::changed();
    pid
}

/// In a `fork` child: it has no children (the handles it copied of its parent's are closed here, in its own table), no `vfork` is running, and its
/// requests to the shell go on the channel it shares with its parent, each call getting its own reply.
pub fn fork_child() {
    let old = core::mem::replace(&mut *CHILDREN.lock(), Children::new());
    // (a `fork` in a handler run inside a wait for a child: the entry is gone with the parent's table, so that wait looks again)
    let me = crate::sig::me();
    me.child_waits.store(0, Ordering::SeqCst);
    me.child_word.fetch_add(1, Ordering::SeqCst);
    for slot in &UNREAPED {
        slot.store(0, Ordering::SeqCst);
    }
    OWED.store(false, Ordering::SeqCst);
    for c in old.all.values() {
        for h in [c.h, c.held] {
            if h != 0 {
                sys::handle_close(h);
            }
        }
    }
    VFORK_ACTIVE.store(0, Ordering::Relaxed);
    // (a `fork` from inside a `vfork` child: the new process is no one's `vfork` child)
    if VFORK_TURN.available() == 0 {
        VFORK_TURN.post();
    }
}

/// Stop the calling process (the default action of `sig`, SIGSTOP or one of its kin): the server suspends it, and the answer comes only
/// after something resumes it. Without a process server nothing can stop it, and nothing happens.
pub fn stop_self(sig: c_int) {
    let pidd = crate::pids::conn();
    if pidd != 0 {
        let _ = rt::pid::stop_myself(pidd, sig as u32);
    }
}

/// Is the calling thread a `vfork` child?
pub fn in_vfork_child() -> bool {
    VFORK_ACTIVE.load(Ordering::Relaxed) == crate::thread::owner_id()
}

/// The wait status of a child: exited with `code`, or killed. Killed is the shell's Ctrl-C (-130: SIGINT), a kill (-1:
/// SIGKILL), a default signal action (`-2000 - signal`, `sig.rs`) or a fault the kernel ended the program for (`-1000 -
/// kind`: SIGILL, SIGBUS or SIGSEGV).
fn wait_status(code: i32) -> c_int {
    match code {
        -130 => 2,
        -1 => 9,
        c if c < crate::sig::SIGNALED_BASE && c > crate::sig::SIGNALED_BASE - 65 => {
            crate::sig::SIGNALED_BASE - c
        }
        c if (-1100..=-1000).contains(&c) => cfmt::sigtab::fault_signal((-1000 - c) as u64),
        c => (c & 0xff) << 8,
    }
}

/// A stand-in for a standard stream the child is not given as a socket (an input at its end, an output nobody reads): one end of a new pair, the other closed.
fn stand_in(input: bool) -> Option<u64> {
    let s = sys::socket_create();
    if s.status != 0 {
        return None;
    }
    let (a, b) = (s.a1 as u64, s.a2 as u64);
    // the end the child holds; ours is closed, so the child sees the end of input or a closed output
    let (keep, drop_) = if input { (a, b) } else { (b, a) };
    sys::handle_close(drop_);
    Some(keep)
}

/// The handle a child's standard stream `slot` is given in the startup message, for a program that reads the roles and not the bundle (a Rust program): a
/// duplicate of the socket if descriptor `slot` is one (a terminal, a pipe's end, a `socketpair`'s), with the marker `tty` for the environment if it is
/// the terminal; else a stand-in. (A C program reads descriptor `slot` from the bundle, which wins; the handle is then closed.)
fn role_handle(passing: &Passing, slot: usize) -> Option<(u64, Option<&'static str>)> {
    let found = passing
        .entries
        .binary_search_by_key(&slot, |(n, _)| *n)
        .ok()
        .map(|i| &passing.entries[i].1);
    if let Some(Entry::Stream(s)) = found {
        let d = sys::handle_duplicate(s.h, crate::fd::rights_for_child(s.h, s.kind));
        if d.status != 0 {
            return None;
        }
        return Some((d.a1 as u64, s.tty.then_some("tty")));
    }
    stand_in(slot == 0).map(|h| (h, None))
}

fn status_errno(st: i32) -> c_int {
    match st {
        s if s == ps::NOT_FOUND => 2,
        s if s == ps::QUOTA => 11,
        s if s == ps::BAD_REQUEST => 22,
        s if s == ps::ARG_TOO_BIG => 7,  // E2BIG
        s if s == ps::ABI_MISMATCH => 8, // ENOEXEC: built for another ABI than this kernel's, or no ABI note (AC1b)
        s if s == ps::TEXT_BUSY => 26,   // ETXTBSY: the program's file is open for writing (OD426)
        -3 => 13, // EACCES: the kernel's ACCESS_DENIED (an image that may not be run, DL4)
        -5 | -15 => 12, // ENOMEM: NO_MEMORY and QUOTA from the kernel (OD188)
        _ => 5,
    }
}

/// How a call to the shell failed.
pub struct ShellError {
    /// The `errno`.
    pub errno: c_int,
    /// Whether the request had left (its handles are then gone). NOT_DELIVERED (a call interrupted before the shell read it, CALL3) is **not sent**: the
    /// request was taken back with its handles, and a caller may send it again.
    pub sent: bool,
    /// The call the shell had begun to read when the wait was interrupted (INTERRUPTED, CALL3), or whose reply could not be copied: [`shell_resume`] waits
    /// for its reply again, and sends nothing. The C library's `block_on` resumes a call that a signal interrupted itself (SGN2).
    #[allow(dead_code)] // (SIG4's restart reads it)
    pub kept: Option<u64>,
}

/// A call's result as this module's callers want it.
fn shell_result(
    r: Result<(usize, usize), rt::rpc::CallError>,
    buf: &[u8; 16],
    got: &[u64; 1],
) -> Result<(Vec<u8>, Option<u64>), ShellError> {
    use rt::abi::status::Status;
    match r {
        Ok((n, nh)) => Ok((buf[..n.min(16)].to_vec(), (nh == 1).then_some(got[0]))),
        Err(e) => {
            let status = e.status();
            let kept = match e {
                rt::rpc::CallError::Interrupted(id) | rt::rpc::CallError::Kept(_, id) => Some(id),
                rt::rpc::CallError::Status(_) | rt::rpc::CallError::TimedOut { .. } => None,
            };
            // (no memory for the request is ENOMEM, as `posix_spawn` says on Linux; only what has no errno of its own is EIO)
            let errno = if status == Status::TimedOut.code() {
                110
            } else if status == Status::Interrupted.code() || status == Status::NotDelivered.code()
            {
                4 // EINTR
            } else {
                status_errno(status)
            };
            Err(ShellError {
                errno,
                sent: !e.not_sent(),
                kept,
            })
        }
    }
}

/// One request to the shell and the reply to it: a `channel_call`, made **once** (OD421): the kernel gives the reply to this call by the reply id it
/// issued, so after a `fork` the parent and the child, which both hold this channel, each get their own, and nothing is sent again. **There is no deadline**
/// (NR13): the shell is a local service, and the call ends with its reply or with the channel's PEER_CLOSED (a shell that ended): a program that waits a long
/// time for a command that runs long is waiting, not failing. The reply's bytes (at most 16) and its handle; on an error, see [`ShellError`].
pub fn shell_call(ch: u64, req: &[u8], hs: &[u64]) -> Result<(Vec<u8>, Option<u64>), ShellError> {
    let mut buf = [0u8; 16];
    let mut got = [0u64; 1];
    let r = rt::rpc::call(ch, req, hs, &mut buf, &mut got, u64::MAX);
    shell_result(r, &buf, &got)
}

/// Wait again for the reply of the call `id` that a [`ShellError`] kept (`channel_call_resume`): it sends nothing.
#[allow(dead_code)] // (the C library's `block_on` resumes a kept call itself, SGN2)
pub fn shell_resume(ch: u64, id: u64) -> Result<(Vec<u8>, Option<u64>), ShellError> {
    let mut buf = [0u8; 16];
    let mut got = [0u64; 1];
    let r = rt::rpc::resume(ch, id, &mut buf, &mut got, u64::MAX);
    shell_result(r, &buf, &got)
}

/// A VMO that holds `strings` (read and transfer only), charged to this program's own job: the strings of a request too long to send inline. An `errno`
/// (`ENOMEM`: the job's quota refused it).
fn strings_vmo(strings: &[u8]) -> Result<u64, c_int> {
    let v = sys::vmo_create_bytes(strings.len() as u64, 0, 0);
    if v.status != 0 {
        return Err(12);
    }
    let vmo = v.a1 as u64;
    let w = sys::vmo_write_all(vmo, 0, strings);
    let d = (w == 0).then(|| {
        sys::handle_duplicate(vmo, Rights::READ.0 | Rights::TRANSFER.0 | Rights::INSPECT.0)
    });
    sys::handle_close(vmo);
    match d {
        Some(d) if d.status == 0 => Ok(d.a1 as u64),
        _ => Err(12),
    }
}

/// Ask the shell to start `argv` with `env` and the three standard streams from `fds`; the process handle, or an `errno`.
/// Is `v` the environment string that carries the descriptor limits (the library's own, not the program's)?
pub fn is_limits(v: &[u8]) -> bool {
    v.strip_prefix(crate::fd::LIMITS_ENV.as_bytes())
        .is_some_and(|rest| rest.first() == Some(&b'='))
}

/// What a true `exec` keeps besides the descriptors and the working directory.
pub(crate) struct Keep {
    pub(crate) blocked: u64,
    pub(crate) ignored: u64,
    pub(crate) umask: u32,
    /// The files (`st_dev`, `st_ino`) whose record locks the `exec` releases.
    pub(crate) release: Vec<(u64, u64)>,
}

/// The connection of an `exec` in place that no request has taken yet: closing it gives the `exec` up.
struct Unsent(u64);

impl Drop for Unsent {
    fn drop(&mut self) {
        if self.0 != 0 {
            sys::handle_close(self.0);
        }
    }
}

/// Start `prog` with what `passing` gives it: the three standard streams in the startup message (for a program that reads those) and every descriptor
/// that crosses in a bundle (for the C library, which reads it before `main`). The process handle and the pid, or an `errno`. `passing` is spent.
fn start(
    prog: &[u8],
    argv: &[Vec<u8>],
    env: &[Vec<u8>],
    mut passing: Passing,
    mut exec: Unsent,
) -> Result<(u64, c_int), c_int> {
    let ch = SPAWN_CH.load(Ordering::Relaxed);
    if ch == 0 {
        return Err(38);
    }
    let a: Vec<&[u8]> = argv.iter().map(|v| v.as_slice()).collect();
    // Linux's rule (LLIM3, OD408), before any handle is duplicated: E2BIG for a string of MAX_ARG_STRLEN (131,072, with its NUL) bytes or more, and for
    // arguments over ARG_MAX (2 MiB): the program's path, every argument and environment string with its NUL, and 8 bytes of pointer for each of those
    // but the path. The library's own entry (the descriptor limits) counts; the shell adds its few after this check and holds the sum to the same limit.
    let limits = crate::fd::limits_env();
    let counted = argv
        .iter()
        .chain(env.iter().filter(|v| !is_limits(v)))
        .chain(limits.iter())
        .map(|v| v.as_slice());
    // (PATH_MAX is 4096 with the NUL: a longer path is ENAMETOOLONG, as `execve` answers on Linux, before E2BIG)
    if prog.len() >= 4096 {
        return Err(36);
    }
    if prog.len() >= proto::startup::ARG_STRLEN_MAX
        || counted
            .clone()
            .any(|s| s.len() >= proto::startup::ARG_STRLEN_MAX)
        || proto::startup::arg_size(prog.len(), counted) > proto::startup::ARG_MAX
    {
        return Err(7);
    }
    let txid = NEXT_TX.fetch_add(1, Ordering::Relaxed);
    // the standard streams: the environment says which are the terminal (the shell passes it on), whatever the caller's own environment said about its own
    let mut env2: Vec<Vec<u8>> = env
        .iter()
        .filter(|v| {
            !(v.starts_with(b"STDIN=")
                || v.starts_with(b"STDOUT=")
                || v.starts_with(b"STDERR=")
                || is_limits(v))
        })
        .cloned()
        .collect();
    env2.extend(crate::fd::limits_env());
    let mut hs: Vec<u64> = Vec::new();
    let close_made = |hs: &[u64]| {
        for &h in hs {
            sys::handle_close(h);
        }
    };
    for i in 0..3 {
        match role_handle(&passing, i) {
            Some((h, marker)) => {
                if let Some(m) = marker {
                    env2.push(
                        [b"STDIN=" as &[u8], b"STDOUT=", b"STDERR="][i]
                            .iter()
                            .chain(m.as_bytes())
                            .copied()
                            .collect(),
                    );
                }
                hs.push(h);
            }
            None => {
                close_made(&hs);
                return Err(24);
            }
        }
    }
    // every descriptor that crosses, in one channel the shell and the launcher pass on unread (DSC2)
    let bundle = match crate::bundle::send(&mut passing) {
        Ok(b) => b,
        Err(e) => {
            close_made(&hs);
            return Err(e);
        }
    };
    hs.push(bundle);
    // (SGN6: the program's PID and its connection to the process server, which the shell's launcher binds before the program starts. It
    // inherits the signal sets the server has of this process)
    let pidd = crate::pids::conn();
    let mut reserved = 0;
    // (an `exec` in place keeps the PID: its connection goes where a new process's registration does)
    let in_place = exec.0 != 0;
    if in_place {
        hs.push(core::mem::take(&mut exec.0));
    } else if pidd != 0 {
        crate::pids::publish();
        match rt::pid::reserve(pidd, 0) {
            Ok(mut r) => {
                reserved = r.pid;
                expect(reserved as c_int);
                hs.push(r.take_conn());
                hs.push(r.take_token());
            }
            Err(e) => {
                close_made(&hs);
                return Err(mapcore::fork::mem_errno(rt::pid::kernel_status(e)));
            }
        }
    }
    // (a program that does not start leaves no entry and nothing running: one never bound goes when its token closes; one bound is reaped
    // and killed here, for a failure that was not the shell's answer (a reply there was no memory to take) can leave it running)
    let gone = move || {
        if reserved != 0 {
            expect_not(reserved as c_int);
            // (just reserved, by this thread: the number is still its own)
            rt::pid::reap(pidd, reserved, 0);
            // (kept for a program still being loaded, and acted on as it is bound)
            let _ = rt::pid::signal(pidd, reserved, 9);
        }
    };
    let e: Vec<&[u8]> = env2.iter().map(|v| v.as_slice()).collect();
    let encoded = if in_place {
        proto::spawn::encode_exec(txid, prog, &a, &e, true)
    } else {
        proto::spawn::encode_registered(txid, prog, &a, &e, true, pidd != 0)
    };
    let req = match encoded {
        Ok(r) => r,
        Err(_) => {
            // E2BIG: the duplicated handles were not sent
            close_made(&hs);
            gone();
            return Err(7);
        }
    };
    // Strings over the inline limit go in a VMO charged to this program's own job, the request's last handle: the shell reads it and closes its handle, and the
    // memory is freed with the last one.
    let req = match req {
        proto::spawn::Encoded::Inline(b) => b,
        proto::spawn::Encoded::Split { head, strings } => match strings_vmo(&strings) {
            Ok(v) => {
                hs.push(v);
                head
            }
            Err(e) => {
                close_made(&hs);
                gone();
                return Err(e);
            }
        },
    };
    match shell_call(ch, &req, &hs) {
        Ok((reply, h)) => match proto::spawn::decode_reply(&reply) {
            Some((_, 0, pid)) if h.is_some() => {
                // (the start went: a file with no stream of its own is written at its end by both sides from now on)
                for f in &passing.appends {
                    f.set_append();
                }
                Ok((
                    h.unwrap_or(0),
                    if reserved != 0 { reserved } else { pid } as c_int,
                ))
            }
            Some((_, st, _)) => {
                if let Some(x) = h {
                    sys::handle_close(x);
                }
                gone();
                Err(status_errno(st))
            }
            _ => {
                if let Some(x) = h {
                    sys::handle_close(x);
                }
                gone();
                Err(5)
            }
        },
        Err(e) => {
            if !e.sent {
                // E2BIG-like refusals before anything left: the duplicated handles were not sent
                close_made(&hs);
            }
            gone();
            Err(e.errno)
        }
    }
}

/// `kill`: a signal to this process runs through `raise`; any other (a PID, a group, everyone) is the process server's.
pub fn kill_pid(pid: c_int, sig: c_int) -> c_int {
    if !(0..=64).contains(&sig) {
        errno::set(22);
        return -1;
    }
    // (`getpid`, not the server's PID alone: a process with no process server reads as 1, and `kill(getpid(), sig)` is still itself)
    if pid > 0 && pid == crate::sig::getpid() {
        return crate::sig::kill_self(sig);
    }
    let pidd = crate::pids::conn();
    if pidd == 0 {
        return kill_child(pid, sig);
    }
    // (a child that never ran and has a number made up here is over: a signal to it does nothing)
    if pid > 0 && crate::spawn::over_already(pid) {
        return 0;
    }
    // (a real-time signal for one process queues; with no memory of this process's for it, it is sent as one instance)
    if pid > 0 && sig >= cfmt::sigrt::FIRST {
        match rt::pid::queue(pidd, pid as u32, sig as u32, 0, 0) {
            Ok(_) => return 0,
            Err(e) if queue_errno(e) != 11 => {
                errno::set(queue_errno(e));
                return -1;
            }
            Err(_) => {}
        }
    }
    match rt::pid::kill(pidd, pid, sig as u32) {
        Ok(_) => {
            // (one of the signals may be for this process: it is taken before `kill` returns)
            if pid <= 0 {
                crate::reactor::drain();
                crate::sig::deliver_as_left();
            }
            0
        }
        Err(e) => {
            errno::set(kill_errno(e));
            -1
        }
    }
}

fn kill_errno(e: i32) -> c_int {
    match e {
        proto::pid::status::NO_PROCESS => 3,
        proto::pid::status::PERMISSION => 1,
        proto::pid::status::NO_MEMORY => 12,
        _ => 22,
    }
}

/// The errno of a `QUEUE` the server refused.
pub(crate) fn queue_errno(e: i32) -> c_int {
    use proto::pid::status;
    match e {
        status::NO_PROCESS => 3,
        status::PERMISSION => 1,
        status::LIMIT | status::NO_MEMORY => 11,
        -15 | -5 => 11,
        _ => 22,
    }
}

fn over_already(pid: c_int) -> bool {
    let g = CHILDREN.lock();
    g.of(pid)
        .and_then(|s| g.all.get(&s))
        .is_some_and(|c| c.done.is_some())
}

/// No process server: of the processes there are numbers for, only a child can be signalled, through its handle.
fn kill_child(pid: c_int, sig: c_int) -> c_int {
    // (the handle of a child is used under the lock: it is closed, under it, as soon as the child's end is heard of)
    let g = CHILDREN.lock();
    let Some(c) = g.of(pid).and_then(|s| g.all.get(&s)) else {
        errno::set(3);
        return -1;
    };
    if c.done.is_none() {
        // (a child's handle is this program's own, with every right: nothing to refuse)
        signal_handle(c.h, sig);
    }
    0
}

/// No process server: `sig` (0: ask only) to the live process of the handle `h`. A signal whose default is to end the process ends it.
/// False if the handle does not have the right for it.
fn signal_handle(h: u64, sig: c_int) -> bool {
    let status = match sig {
        19..=22 => sys::process_suspend(h).status,
        18 => sys::process_resume(h).status,
        0 | 17 | 23 | 28 => 0,
        _ => {
            let code = if sig == 9 {
                -1
            } else {
                crate::sig::SIGNALED_BASE - sig
            };
            sys::process_kill(h, code).status
        }
    };
    // (`BadState`: it ended, or was killed, since it was looked at; anything else did nothing: no right, or a handle that is no process's)
    status == 0 || status == rt::abi::status::Status::BadState.code()
}

/// Ask the shell about the terminal (it answers a program of the foreground job): the answer (`proto::spawn::TERM_*`), or an `errno`
/// (`ENOTTY` when the program is not the foreground job or is not on a terminal).
pub fn term_via_shell(what: u16, value: u32) -> Result<u32, c_int> {
    let ch = SPAWN_CH.load(Ordering::Relaxed);
    if ch == 0 {
        return Err(25);
    }
    let txid = NEXT_TX.fetch_add(1, Ordering::Relaxed);
    let Ok(req) = proto::spawn::encode_term(txid, what, value) else {
        return Err(12);
    };
    match shell_call(ch, &req, &[]) {
        Ok((reply, h)) => {
            if let Some(x) = h {
                sys::handle_close(x);
            }
            match proto::spawn::decode_reply(&reply) {
                Some((_, 0, v)) => Ok(v),
                Some((_, _, _)) => Err(25),
                _ => Err(5),
            }
        }
        Err(e) => Err(if e.sent { e.errno } else { 25 }),
    }
}

/// `argv[0]` as the shell knows commands: a bare name, or `/bin/name`.
fn command_name(file: &[u8]) -> Option<&[u8]> {
    let n = file.strip_prefix(b"/bin/").unwrap_or(file);
    (!n.is_empty() && !n.contains(&b'/')).then_some(n)
}

/// What to ask the shell to start for `exec*(file, args)` or `posix_spawn(file, args)`: the program's name in the image, and its
/// `argv`. A bare name or `/bin/name` is a program of the image; **`sh` is the compat shell** (BusyBox `hush`, `ish` being the system
/// shell, which programs do not talk to: T139), so `execl("/bin/sh", "sh", "-c", cmd)` and `system` work the way programs expect;
/// a path to a file that starts with `#!` is that interpreter run on the file (`#!/bin/sh`, `#!/bin/busybox sh`).
///
/// **The only place that looks at the execute bit** (OD517): a file named by a path with none is `EACCES`, as on Linux, the script and each interpreter
/// that is itself a path. A program of the image (bare or `/bin/name`) is not asked about: the shell runs `bin/<name>` of the boot image, every one of
/// which the memory filesystem shows as executable and holds read-only with `/bin` itself, so none can be unmarked, replaced or added.
unsafe fn plan(
    file: &[u8],
    args: Vec<Vec<u8>>,
    depth: u32,
) -> Result<(Vec<u8>, Vec<Vec<u8>>), c_int> {
    if let Some(name) = command_name(file) {
        if name == b"sh" {
            let mut v: Vec<Vec<u8>> = alloc::vec![b"busybox".to_vec(), b"hush".to_vec()];
            v.extend(args.into_iter().skip(1));
            return Ok((b"busybox".to_vec(), v));
        }
        return Ok((name.to_vec(), args));
    }
    if depth >= 4 {
        return Err(40); // ELOOP: interpreters naming scripts
    }
    // a script: its first line names the interpreter
    let mut path = file.to_vec();
    path.push(0);
    let mut st: crate::fd::Stat = core::mem::zeroed();
    if crate::fd::stat(path.as_ptr() as *const c_char, &mut st) != 0 {
        return Err(errno::get());
    }
    if st.st_mode & 0o170_000 != crate::fd::S_IFREG || st.st_mode & 0o111 == 0 {
        return Err(13); // EACCES
    }
    let fd = crate::fd::open(path.as_ptr() as *const c_char, 0, 0);
    if fd < 0 {
        return Err(2);
    }
    let mut head = [0u8; 256];
    let n = crate::fd::read(fd, head.as_mut_ptr() as *mut c_void, head.len());
    crate::fd::close(fd);
    let n = n.max(0) as usize;
    if n < 3 || &head[..2] != b"#!" {
        return Err(8); // ENOEXEC
    }
    let line = head[2..n].split(|&b| b == b'\n').next().unwrap_or(&[]);
    let mut words = line
        .split(|&b| b == b' ' || b == b'\t')
        .filter(|w| !w.is_empty());
    let Some(interp) = words.next() else {
        return Err(8);
    };
    let mut argv: Vec<Vec<u8>> = alloc::vec![interp.to_vec()];
    if let Some(opt) = words.next() {
        argv.push(opt.to_vec()); // (one optional argument, as on Linux: the rest of the line is not split)
    }
    argv.push(file.to_vec());
    argv.extend(args.into_iter().skip(1));
    plan(interp, argv, depth + 1)
}

// SAFETY (callers): `p` is a NULL-terminated array of NUL-terminated strings.
unsafe fn string_array(p: *const *const c_char) -> Vec<Vec<u8>> {
    let mut v = Vec::new();
    if p.is_null() {
        return v;
    }
    let mut i = 0;
    while !(*p.add(i)).is_null() {
        v.push(CStr::from_ptr(*p.add(i)).to_bytes().to_vec());
        i += 1;
    }
    v
}

unsafe fn current_env() -> Vec<Vec<u8>> {
    string_array(crate::stdlib::ENVIRON as *const *const c_char)
}

// ---- vfork ----

/// Where `vfork` was called (the `setjmp` layout, the whole of a `jmp_buf`: `setjmp` and `longjmp` use its last words), and which thread is a `vfork` child now (its owner id; 0 for none).
#[no_mangle]
pub static mut VFORK_BUF: JmpBuf = [0; JMP_BUF_WORDS];
#[no_mangle]
pub static VFORK_ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// One `vfork` child at a time in a process: where it comes back to and what its end restores are single. Held from `vfork` until
/// the child has started a program or ended; another thread's `vfork` meanwhile waits for that.
static VFORK_TURN: Semaphore = Semaphore::new(1);

core::arch::global_asm!(
    r#"
    .section .text.vfork,"ax",@progbits
    .globl vfork
vfork:
    addi sp, sp, -16
    sd ra, 8(sp)
    call vfork_prepare
    ld ra, 8(sp)
    addi sp, sp, 16
    la a0, VFORK_BUF
    tail setjmp
"#
);

/// Called by `vfork` before it records where to come back to: a child is about to run, and what it does to the signal
/// dispositions and the mask is its own, not its parent's.
#[no_mangle]
extern "C" fn vfork_prepare() {
    let _entry = crate::sig::enter();
    // (undefined in POSIX; waiting for the turn this thread holds would hang it for good)
    assert!(!in_vfork_child(), "vfork called in a vfork child");
    assert!(
        VFORK_TURN.wait_until(u64::MAX),
        "the wait for the vfork turn failed"
    );
    crate::sig::vfork_save();
    crate::fd::vfork_enter();
    VFORK_ACTIVE.store(crate::thread::owner_id(), Ordering::Relaxed);
}

extern "C" {
    fn longjmp(buf: *mut u64, val: c_int) -> !;
}

/// The `vfork` child is done (it started the program with that pid, or ended with that code): back to the caller of `vfork`,
/// with the child's pid.
fn vfork_return(end: Result<c_int, i32>) -> ! {
    VFORK_ACTIVE.store(0, Ordering::Relaxed);
    crate::sig::vfork_restore();
    // (another thread may have told the server of the child's dispositions meanwhile)
    crate::pids::publish();
    crate::fd::vfork_leave();
    // (after the parent's signal state is back: a child that is over is a SIGCHLD of the parent's)
    let pid = end.unwrap_or_else(ended_child);
    // SAFETY: `VFORK_BUF` was filled by this thread's `vfork`, and no other writes it while this one holds the turn.
    let mut back = unsafe { core::ptr::addr_of!(VFORK_BUF).read() };
    VFORK_TURN.post();
    // SAFETY: the frame `back` describes is still live (the child may not return from it), and nothing runs between the copy
    // on this thread's stack and `longjmp`'s reading of it.
    unsafe { longjmp(back.as_mut_ptr(), pid) }
}

/// `_exit` in a `vfork` child: the child ended with `code`; the caller of `vfork` resumes.
pub fn vfork_child_exit(code: c_int) {
    if in_vfork_child() {
        vfork_return(Err(code));
    }
}

// ---- exec ----

/// Ask for the program. Everything that allocates ends here, before any `longjmp` out of `exec_with`.
unsafe fn exec_start(
    file: *const c_char,
    argv: *const *const c_char,
    envp: Option<*const *const c_char>,
) -> Result<(u64, c_int), c_int> {
    if file.is_null() || argv.is_null() {
        return Err(14);
    }
    let (name, args) = plan(CStr::from_ptr(file).to_bytes(), string_array(argv), 0)?;
    let env = match envp {
        Some(e) => string_array(e),
        None => current_env(),
    };
    // the program is named by the file; `argv[0]` is what the program sees (an applet name, usually). Every descriptor not marked close-on-exec crosses (a
    // standard stream marked close-on-exec is not passed: the program sees it closed), and so does the working directory.
    let mut passing = Spawned::of_table()?.passing()?;
    // (a wall-clock timerfd is turned by the program from now on; a `vfork` child's are its parent's)
    let mut walls = if in_vfork_child() {
        Default::default()
    } else {
        crate::ptimer::walls_take(&mut passing)?
    };
    // (`alarm` runs on in the program; a `vfork` child has none of its own)
    let alarm = if in_vfork_child() {
        None
    } else {
        crate::ptimer::alarm_take()
    };
    passing.alarm = alarm;
    crate::testhooks::exec_hold();
    let started = start(&name, &args, &env, passing, Unsent(0));
    if let (Err(_), Some((deadline, period))) = (&started, alarm) {
        crate::ptimer::alarm_inherit(deadline, period);
    }
    if started.is_ok() {
        walls.gone();
    }
    started
}

/// The program's strings for `/proc`: each argument and then each environment string, its length before it.
fn proc_strings(args: &[Vec<u8>], env: &[Vec<u8>]) -> Option<rt::pid::Strings> {
    let len: usize = args.iter().chain(env).map(|s| 4 + s.len()).sum();
    let mut block = Vec::new();
    block.try_reserve_exact(len).ok()?;
    for s in args.iter().chain(env) {
        block.extend_from_slice(&(s.len() as u32).to_le_bytes());
        block.extend_from_slice(s);
    }
    // (the server keeps it, to show it: with the rights a new VMO has)
    let v = sys::vmo_create_bytes(len as u64, 0, 0);
    if v.status != 0 {
        return None;
    }
    let vmo = v.a1 as u64;
    if sys::vmo_write_all(vmo, 0, &block) != 0 {
        sys::handle_close(vmo);
        return None;
    }
    Some(rt::pid::Strings {
        vmo,
        argc: args.len() as u32,
        envc: env.len() as u32,
        len: len as u64,
    })
}

/// The true `exec` (SGN9): the program is started on a connection `EXEC_PREPARE` gave, its `HELLO` is held, and `EXEC_COMMIT` puts it in this
/// process's place under its PID; this process then ends. Returns only with the `errno` of a failure, which has changed nothing.
unsafe fn exec_in_place(
    pidd: u64,
    file: *const c_char,
    argv: *const *const c_char,
    envp: Option<*const *const c_char>,
) -> c_int {
    let pid_errno = |e: i32| mapcore::fork::mem_errno(rt::pid::kernel_status(e));
    if file.is_null() || argv.is_null() {
        return 14;
    }
    let planned = || -> Result<_, c_int> {
        let (name, args) = plan(CStr::from_ptr(file).to_bytes(), string_array(argv), 0)?;
        let env = match envp {
            Some(e) => string_array(e),
            None => current_env(),
        };
        let spawned = Spawned::of_table()?;
        let release = crate::fd::locks::released_by(spawned.closing_on_exec())?;
        let passing = spawned.passing()?;
        Ok((name, args, env, passing, release))
    };
    let (name, args, env, mut passing, release) = match planned() {
        Ok(p) => p,
        Err(e) => return e,
    };
    // (another thread's `exec` waits here until this one has failed; if it succeeds, the process ends. Taken once the program's
    // memory has been read)
    let _one = match EXECS.lock() {
        Ok(g) => g,
        Err(e) => return e,
    };
    let conn = match rt::pid::exec_prepare(pidd) {
        Ok(c) => Unsent(c),
        Err(e) => return pid_errno(e),
    };
    // (from here the server pushes nothing: what it had pushed is taken now, so that the signals passed on are whole)
    crate::reactor::drain();
    // (the server is what the new program learns of the children from: what it was not told is told now)
    flush_unreaped(pidd);
    let told = tell_untold(pidd);
    // (what the server holds and could not be asked for, and what it could not be told, would go with this image: a plain failure)
    if !told
        || crate::reactor::refused()
        || crate::reactor::unacked()
        || UNREAPED.iter().any(|s| s.load(Ordering::SeqCst) != 0)
    {
        let _ = rt::pid::exec_abort(pidd);
        crate::reactor::drain();
        return 12;
    }
    let (_, ignored, _) = crate::sig::sets();
    let blocked = crate::sig::me().mask.load(Ordering::Relaxed);
    // (the alarm is the PID's: stopped here, armed by the program once it has the PID, or armed again if it never does, so it fires once)
    let alarm = crate::ptimer::alarm_take();
    passing.alarm = alarm;
    passing.keep = Some(Keep {
        blocked,
        ignored,
        umask: crate::fd::UMASK.load(Ordering::Relaxed),
        release,
    });
    let failed = |e: c_int| {
        // (what the server kept is this process's again. An answer of BAD_REQUEST is an exec it has given up itself)
        let _ = rt::pid::exec_abort(pidd);
        crate::pids::publish();
        if let Some((deadline, period)) = alarm {
            crate::ptimer::alarm_inherit(deadline, period);
        }
        crate::reactor::drain();
        e
    };
    // (as the alarm: the program turns the wall-clock timerfds; a return from here on gives them back)
    let _walls = match crate::ptimer::walls_take(&mut passing) {
        Ok(w) => w,
        Err(e) => return failed(e),
    };
    crate::testhooks::exec_hold();
    let h = match start(&name, &args, &env, passing, conn) {
        Ok((h, _)) => h,
        Err(e) => return failed(e),
    };
    let pending = match crate::sig::take_all_pending(pidd) {
        Ok(p) => p,
        Err(e) => return failed(e),
    };
    let strings = proc_strings(&args, &env);
    match rt::pid::exec_commit(pidd, h, blocked, pending, strings) {
        // (no exit handlers, no flushing: this program is gone, and the new one has the PID)
        Ok(()) => sys::exit(0),
        Err(e) => {
            for sig in (1..=64).filter(|s| pending & (1 << (s - 1)) != 0) {
                crate::sig::post(sig);
            }
            // (a `sigwait` that looked while they were taken looks again)
            if pending != 0 {
                crate::reactor::changed();
            }
            // (the program that was started hears its `HELLO` fail as the connection closes, and ends: its handle went with the call)
            failed(pid_errno(e))
        }
    }
}

unsafe fn exec_with(
    file: *const c_char,
    argv: *const *const c_char,
    envp: Option<*const *const c_char>,
) -> c_int {
    let pidd = crate::pids::conn();
    // (a `vfork` child is its parent: its `exec` starts a child, and must not move the parent's PID)
    if pidd != 0 && !in_vfork_child() {
        errno::set(exec_in_place(pidd, file, argv, envp));
        return -1;
    }
    match exec_start(file, argv, envp) {
        Err(e) => {
            errno::set(e);
            -1
        }
        Ok((h, pid)) => {
            if in_vfork_child() {
                let (pid, _) = adopt_child(pid, h);
                vfork_return(Ok(pid))
            }
            // **No process server** (a test's program): there is no PID to move, so this process waits for the program and ends with its
            // status. The program has started, so what this process held is let go of: the program has its own (a pipe's reader must see the
            // end when the program closes it).
            // (this process's timers are over: `alarm`'s time is the program's now)
            crate::ptimer::release_for_exec();
            crate::fd::release_for_exec();
            loop {
                match crate::sig::wait_any(&[(h, signals::TERMINATED)], u64::MAX, true) {
                    crate::sig::Wait::Ready(_) => break,
                    // (the program is this process now: without room to hear signals meanwhile, its end is all that is waited for)
                    crate::sig::Wait::NoRoom => {
                        while sys::object_wait(h, signals::TERMINATED, u64::MAX).status
                            == rt::abi::status::Status::Interrupted.code()
                        {
                            crate::sig::deliver();
                        }
                        break;
                    }
                    _ => {}
                }
            }
            let code = sys::process_exit_code(h).a1 as i64 as i32;
            sys::handle_close(h);
            crate::compat::_exit(code)
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn execve(
    file: *const c_char,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    exec_with(file, argv, Some(envp))
}

#[no_mangle]
pub unsafe extern "C" fn execv(file: *const c_char, argv: *const *const c_char) -> c_int {
    let _entry = crate::sig::enter();
    exec_with(file, argv, None)
}

#[no_mangle]
pub unsafe extern "C" fn execvp(file: *const c_char, argv: *const *const c_char) -> c_int {
    let _entry = crate::sig::enter();
    exec_with(file, argv, None)
}

#[no_mangle]
pub unsafe extern "C" fn execvpe(
    file: *const c_char,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    exec_with(file, argv, Some(envp))
}

// ---- posix_spawn ----

/// One file action, kept until the spawn.
enum Action {
    Dup2(c_int, c_int),
    Close(c_int),
    Open(c_int, Vec<u8>, c_int),
    Chdir(Vec<u8>),
}

/// `posix_spawn_file_actions_t` is `{ void *actions }`: a boxed list of actions.
#[repr(C)]
pub struct FileActions {
    list: *mut Vec<Action>,
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_init(fa: *mut FileActions) -> c_int {
    let _entry = crate::sig::enter();
    (*fa).list = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(Vec::new()));
    0
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_destroy(fa: *mut FileActions) -> c_int {
    let _entry = crate::sig::enter();
    if !(*fa).list.is_null() {
        drop(alloc::boxed::Box::from_raw((*fa).list));
        (*fa).list = core::ptr::null_mut();
    }
    0
}

unsafe fn add_action(fa: *mut FileActions, a: Action) -> c_int {
    if (*fa).list.is_null() {
        return 22;
    }
    let l = &mut *(*fa).list;
    if l.try_reserve(1).is_err() {
        return 12;
    }
    l.push(a);
    0
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_adddup2(
    fa: *mut FileActions,
    fd: c_int,
    to: c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    if fd < 0 || to < 0 {
        return 9;
    }
    add_action(fa, Action::Dup2(fd, to))
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_addclose(
    fa: *mut FileActions,
    fd: c_int,
) -> c_int {
    let _entry = crate::sig::enter();
    if fd < 0 {
        return 9;
    }
    add_action(fa, Action::Close(fd))
}

/// `addopen`: at the spawn, `path` is opened with `flags` and is descriptor `fd` of the program (what `open` would do, in the order the actions were added).
/// `mode` is not used: the file systems here give files one mode.
#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_addopen(
    fa: *mut FileActions,
    fd: c_int,
    path: *const c_char,
    flags: c_int,
    _mode: u32,
) -> c_int {
    let _entry = crate::sig::enter();
    if fd < 0 {
        return 9;
    }
    if path.is_null() {
        return 22;
    }
    let p = CStr::from_ptr(path).to_bytes();
    let mut v = Vec::new();
    if v.try_reserve_exact(p.len()).is_err() {
        return 12;
    }
    v.extend_from_slice(p);
    add_action(fa, Action::Open(fd, v, flags))
}

/// `addchdir_np` (glibc 2.29, musl 1.2.5): the program's working directory is `path`.
#[no_mangle]
pub unsafe extern "C" fn posix_spawn_file_actions_addchdir_np(
    fa: *mut FileActions,
    path: *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    if path.is_null() {
        return 22;
    }
    let p = CStr::from_ptr(path).to_bytes();
    let mut v = Vec::new();
    if v.try_reserve_exact(p.len()).is_err() {
        return 12;
    }
    v.extend_from_slice(p);
    add_action(fa, Action::Chdir(v))
}

/// The descriptors a program is started with when its starter asked for `actions` (none: the starter's own, as `exec` has them): the table is a copy and
/// each action is done to the copy in order, so an action that fails fails the start with nothing begun and nothing of the caller's changed. There is no
/// `POSIX_SPAWN_CLOEXEC_DEFAULT` (a glibc 2.34 extension): a descriptor is passed unless it is close-on-exec, and the attribute is not looked at.
fn passing_for(actions: Option<&[Action]>) -> Result<Passing, c_int> {
    let mut sp = Spawned::of_table()?;
    for a in actions.unwrap_or(&[]) {
        match a {
            Action::Dup2(f, t) => sp.dup2(*f, *t)?,
            Action::Close(f) => sp.close(*f)?,
            Action::Open(f, p, fl) => sp.open(*f, p, *fl)?,
            Action::Chdir(p) => sp.chdir(p)?,
        }
    }
    sp.passing()
}

unsafe fn spawn_impl(
    pid: *mut c_int,
    file: *const c_char,
    fa: *const FileActions,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    let (name, args) = match plan(CStr::from_ptr(file).to_bytes(), string_array(argv), 0) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let actions = if !fa.is_null() && !(*fa).list.is_null() {
        Some((*(*fa).list).as_slice())
    } else {
        None
    };
    let passing = match passing_for(actions) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let env = string_array(envp);
    match start(&name, &args, &env, passing, Unsent(0)) {
        Ok((h, spid)) => {
            let (p, _) = adopt_child(spid, h);
            if !pid.is_null() {
                *pid = p;
            }
            0
        }
        Err(e) => e,
    }
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawn(
    pid: *mut c_int,
    file: *const c_char,
    fa: *const FileActions,
    _attr: *const c_void,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    spawn_impl(pid, file, fa, argv, envp)
}

#[no_mangle]
pub unsafe extern "C" fn posix_spawnp(
    pid: *mut c_int,
    file: *const c_char,
    fa: *const FileActions,
    _attr: *const c_void,
    argv: *const *const c_char,
    envp: *const *const c_char,
) -> c_int {
    let _entry = crate::sig::enter();
    spawn_impl(pid, file, fa, argv, envp)
}

// ---- waiting and killing ----

/// `WNOHANG`, `WUNTRACED` and `WCONTINUED`.
const WNOHANG: c_int = 1;
const WUNTRACED: c_int = 2;
const WCONTINUED: c_int = 8;

/// What a look at the children found for `waitpid`.
enum Look {
    /// A child to report: its pid and wait status.
    Found(c_int, c_int),
    None,
    /// Nothing yet.
    Wait,
}

/// Which children a wait is for (DSC5): any, the ones with a pid, or the one a `pidfd` names by the koid of its process (found by `Children::by_koid`).
#[derive(Clone, Copy)]
enum Sel {
    Any,
    Pid(c_int),
    Group(c_int),
    Koid(u64),
}

impl Sel {
    /// `waitpid`'s argument: a pid above 0, -1 for any, 0 for the caller's group, `-g` for group `g`.
    fn of_pid(pid: c_int) -> Sel {
        match pid {
            -1 => Sel::Any,
            0 => Sel::Group(crate::pids::pgrp() as c_int),
            p if p > 0 => Sel::Pid(p),
            g => Sel::Group(g.saturating_neg()),
        }
    }
}

/// What a wait asks for: `waitpid` is `exited` and takes what it reports; `waitid` says which of the three it wants (`WEXITED`) and whether it takes (`WNOWAIT`).
#[derive(Clone, Copy)]
struct Ask {
    sel: Sel,
    options: c_int,
    exited: bool,
    nowait: bool,
}

/// Wait as `ask` says: the child found (its pid and wait status), `Ok(None)` for `WNOHANG` with nothing to report, or the errno (`ECHILD`: nothing to wait for; `EINTR`).
fn wait_for(ask: Ask) -> Result<Option<(c_int, c_int)>, c_int> {
    // (a child taken may leave another for a waiter asleep)
    let look = || {
        let mut marked = None;
        let found = {
            let mut g = CHILDREN.lock();
            // (no child is taken while the list is incomplete: a walk that is asked again would bring back one that was)
            if children_owed() {
                return None;
            }
            g.purge();
            let found = g.look(ask, true);
            if let Look::Found(pid, status) = found {
                // (a stop or a going on that was taken: the server is told which)
                if !ask.nowait && (status & 0xff == 0x7f || status == 0xffff) {
                    marked = g
                        .living(pid)
                        .and_then(|s| g.all.get(&s).map(|c| (s, pid, c.turn)));
                }
                g.wake();
            }
            found
        };
        if let Some((serial, pid, turn)) = marked {
            mark_taken(serial, pid, turn);
        }
        Some(found)
    };
    loop {
        if crate::pids::conn() == 0 {
            scan_all();
        } else {
            crate::reactor::list_children();
            crate::reactor::drain();
        }
        // (`None`: the server has not given the children yet)
        let Some(found) = look() else {
            return Err(12);
        };
        match found {
            Look::Found(p, st) => return Ok(Some((p, st))),
            Look::None => return Err(10), // ECHILD
            // (what the server holds of the children cannot be had: the call says so)
            Look::Wait if crate::reactor::refused() => return Err(12),
            Look::Wait if ask.options & WNOHANG != 0 => return Ok(None),
            Look::Wait => {}
        }
        if let crate::sig::Wait::Interrupted = sleep_for_a_child(ask)? {
            // (the signal may be the news of this child's end: it is then reported, as the call's answer comes first; and with no child left
            // to wait for, as under `SA_NOCLDWAIT`, the answer is that)
            return match look() {
                Some(Look::Found(p, st)) => Ok(Some((p, st))),
                Some(Look::None) => Err(10), // ECHILD
                _ => Err(4),                 // EINTR
            };
        }
    }
}

/// Sleep until something may have happened to a child `ask` is about, or a handler ran. The thread is on the list of waiters with a
/// word of its own meanwhile, so that an event wakes the one it is for. `ENOMEM`: there is no room to wait.
fn sleep_for_a_child(ask: Ask) -> Result<crate::sig::Wait, c_int> {
    // (a thread that may sleep where only an interrupt wakes it has a handle for one)
    let interrupted = crate::pids::conn() == 0 || !crate::sigthread::running();
    if interrupted {
        crate::sigsend::first_thread();
    }
    let me = crate::sig::me();
    let (seen, id);
    {
        let mut g = CHILDREN.lock();
        // (looked at again with the lock, so that nothing recorded since the look is slept through)
        if !matches!(g.look(ask, false), Look::Wait) {
            return Ok(crate::sig::Wait::Ready(0));
        }
        // (an ask refused since the caller looked rouses only the listed, under this lock: asked again instead)
        if crate::reactor::refused() {
            return Ok(crate::sig::Wait::Ready(0));
        }
        if g.waiters.try_reserve(1).is_err() {
            return Err(12);
        }
        seen = me.child_word.load(Ordering::SeqCst);
        me.child_waits.fetch_add(1, Ordering::SeqCst);
        id = NEXT_SERIAL.fetch_add(1, Ordering::SeqCst);
        g.waiters.push(Waiter {
            id,
            ask,
            thread: me,
            interrupted,
        });
    }
    // (a continue someone else makes is told of too: the wait has no deadline, NR13)
    let woken = crate::sig::wait_change((&me.child_word, seen), u64::MAX, true);
    {
        let mut g = CHILDREN.lock();
        // (its own entry; gone already if a wake took it)
        if let Some(i) = g.waiters.iter().position(|w| w.id == id) {
            g.waiters.swap_remove(i);
        }
        // (a jump or the thread's end took the count with the entry)
        let _ = me
            .child_waits
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        // (woken for a child and not to look: the wake is another's)
        if crate::cancel::interrupts() || matches!(woken, crate::sig::Wait::NoRoom) {
            g.wake();
        }
    }
    match woken {
        crate::sig::Wait::NoRoom => Err(12),
        w => Ok(w),
    }
}

/// The calling thread leaves its waits for a child without returning from them (a `longjmp` out of a handler, its end): its entries go,
/// a wait it is still inside looks again, and whatever it was woken for is another's.
pub(crate) fn abandon_waits() {
    let me = crate::sig::me();
    if me.child_waits.swap(0, Ordering::SeqCst) == 0 {
        return;
    }
    crate::sig::quietly(|| {
        let mut g = CHILDREN.lock();
        g.waiters.retain(|w| !core::ptr::eq(w.thread, me));
        me.child_word.fetch_add(1, Ordering::SeqCst);
        g.wake();
    });
}

#[no_mangle]
pub unsafe extern "C" fn waitpid(pid: c_int, status: *mut c_int, options: c_int) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    let give = |found: c_int, st: c_int| {
        if !status.is_null() {
            *status = st;
        }
        // (a pending signal is delivered as the call returns, as on Linux: the `SIGCHLD` of a child reported here does not
        // wait to interrupt a later call)
        crate::sig::deliver_as_left();
        found
    };
    match wait_for(Ask {
        sel: Sel::of_pid(pid),
        options,
        exited: true,
        nowait: false,
    }) {
        Ok(Some((p, st))) => give(p, st),
        Ok(None) => 0,
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

const P_ALL: c_int = 0;
const P_PID: c_int = 1;
const P_PGID: c_int = 2;
const P_PIDFD: c_int = 3;
const WEXITED: c_int = 4;
const WNOWAIT: c_int = 0x0100_0000;
const SIGCHLD: i32 = 17;

/// `waitid` (DSC5): P_ALL, P_PID, P_PGID and P_PIDFD, with `WEXITED`, `WSTOPPED`, `WCONTINUED`, `WNOHANG` and `WNOWAIT`.
/// A report is a `siginfo_t` (`si_signo` SIGCHLD, `si_code` CLD_*, `si_pid`, `si_uid`, `si_status`); with nothing to report under `WNOHANG` it is all zeros and the call returns 0.
#[no_mangle]
pub unsafe extern "C" fn waitid(idtype: c_int, id: u32, info: *mut u8, options: c_int) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    const KNOWN: c_int = WNOHANG | WEXITED | WUNTRACED | WCONTINUED | WNOWAIT;
    if options & !KNOWN != 0 || options & (WEXITED | WUNTRACED | WCONTINUED) == 0 {
        errno::set(22);
        return -1;
    }
    let mut options = options;
    let mut nonblocking = false;
    let sel = match idtype {
        P_ALL => Sel::Any,
        P_PID if (id as c_int) <= 0 => {
            errno::set(22);
            return -1;
        }
        P_PIDFD if (id as c_int) < 0 => {
            errno::set(22);
            return -1;
        }
        P_PID => Sel::Pid(id as c_int),
        P_PGID if (id as c_int) < 0 => {
            errno::set(22);
            return -1;
        }
        P_PGID if id == 0 => Sel::Group(crate::pids::pgrp() as c_int),
        P_PGID => Sel::Group(id as c_int),
        P_PIDFD => match crate::fdkinds::pidfd_of(id as c_int) {
            Ok(p) => {
                if p.nonblock {
                    // (`PIDFD_NONBLOCK`: the wait does not block, and with nothing to report is `EAGAIN` unless the caller asked for `WNOHANG` itself)
                    nonblocking = options & WNOHANG == 0;
                    options |= WNOHANG;
                }
                if p.koid != 0 {
                    Sel::Koid(p.koid)
                } else {
                    Sel::Pid(p.pid)
                }
            }
            Err(e) => {
                errno::set(e);
                return -1;
            }
        },
        _ => {
            errno::set(22);
            return -1;
        }
    };
    if !info.is_null() {
        // SAFETY: the caller's `siginfo_t`, 128 bytes (the contract of `waitid`).
        core::ptr::write_bytes(info, 0, SIGINFO_BYTES);
    }
    match wait_for(Ask {
        sel,
        options,
        exited: options & WEXITED != 0,
        nowait: options & WNOWAIT != 0,
    }) {
        Ok(Some((pid, st))) => {
            if !info.is_null() {
                let (code, status) = if st == 0xffff {
                    (CLD_CONTINUED, SIGCONT as c_int)
                } else if st & 0xff == 0x7f {
                    (CLD_STOPPED, (st >> 8) & 0xff)
                } else if st & 0x7f == 0 {
                    (CLD_EXITED, (st >> 8) & 0xff)
                } else {
                    (CLD_KILLED, st & 0x7f)
                };
                // SAFETY: the caller's `siginfo_t` (128 bytes): `si_signo`, `si_errno`, `si_code`, then `si_pid`, `si_uid` and `si_status` where the union of the SIGCHLD fields starts.
                (info as *mut i32).write(SIGCHLD);
                (info.add(8) as *mut i32).write(i32::from(code));
                (info.add(16) as *mut i32).write(pid);
                (info.add(20) as *mut u32).write(crate::compat::getuid());
                (info.add(24) as *mut i32).write(status);
            }
            crate::sig::deliver_as_left();
            0
        }
        Ok(None) if nonblocking => {
            errno::set(11); // EAGAIN
            -1
        }
        Ok(None) => 0,
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

/// `sizeof(siginfo_t)`.
const SIGINFO_BYTES: usize = 128;

// ---- pidfd (DSC5) ----

/// What a `pidfd` is made of: the process handle (a duplicate, 0 if the child was over and its handle gone when it was made), the pid and the
/// koid that names the PID whatever `exec`s it makes (its first process's).
pub struct PidRef {
    pub handle: u64,
    pub pid: c_int,
    pub koid: u64,
}

/// `pidfd_open(pid)`: a child of this process, or any process the server lets this one see (`ESRCH` for the rest).
pub fn pid_open(pid: c_int) -> Result<PidRef, c_int> {
    if pid <= 0 {
        return Err(22);
    }
    {
        let g = CHILDREN.lock();
        // (one had from the server's list has no handle here while it runs: the server gives one, below)
        if let Some(c) = g
            .of(pid)
            .and_then(|s| g.all.get(&s))
            .filter(|c| c.h != 0 || c.done.is_some() || crate::pids::conn() == 0)
        {
            if c.h == 0 {
                // (over, and its handle was let go when its end was heard of: the pidfd is ready, and holds nothing)
                return Ok(PidRef {
                    handle: 0,
                    pid: c.pid,
                    koid: c.koid,
                });
            }
            let d = sys::handle_duplicate(c.h, Rights::SAME.0);
            if d.status != 0 {
                return Err(
                    if d.status == rt::abi::status::Status::AccessDenied.code() {
                        1
                    } else {
                        12
                    },
                );
            }
            return Ok(PidRef {
                handle: d.a1 as u64,
                pid: c.pid,
                koid: c.koid,
            });
        }
    }
    let pidd = crate::pids::conn();
    if pidd == 0 {
        return Err(3);
    }
    let (handle, koid) = rt::pid::pidfd_named(pidd, pid as u32).map_err(kill_errno)?;
    // (a child listed before it was a process is found by the koid from now on)
    let mut g = CHILDREN.lock();
    if let Some(serial) = g.living(pid) {
        if let Some(c) = g.all.get_mut(&serial).filter(|c| c.koid == 0) {
            c.koid = koid;
            g.by_koid.insert(koid, serial);
        }
    }
    Ok(PidRef { handle, pid, koid })
}

/// `pidfd_send_signal`: a signal to the process a pidfd names, by its koid, which is the kernel's answer for the handle (a number
/// passed with it is not believed, SKT8). One that is over, and not a child waiting for its parent, is `ESRCH`.
pub fn pid_signal(p: &PidRef, sig: c_int) -> c_int {
    let child_pid = if p.koid != 0 {
        let g = CHILDREN.lock();
        g.by_koid
            .get(&p.koid)
            .and_then(|serial| g.all.get(serial))
            .map(|c| c.pid)
    } else {
        None
    };
    if !(0..=64).contains(&sig) {
        errno::set(22);
        return -1;
    }
    // (the handle's process may have ended by an `exec`, so only the server says whether the PID has: without one, the handle does)
    let over = p.handle == 0 || sys::object_signals(p.handle).a1 as u32 & signals::TERMINATED != 0;
    let pidd = crate::pids::conn();
    if pidd == 0 {
        if over {
            // (a child not yet waited for: a signal to it does nothing)
            if child_pid.is_some() {
                return 0;
            }
            errno::set(3);
            return -1;
        }
        return match child_pid {
            Some(pid) => kill_child(pid, sig),
            // (another's child, by a pidfd this program was given: the handle in it is what it may do)
            None => {
                if signal_handle(p.handle, sig) {
                    0
                } else {
                    errno::set(1);
                    -1
                }
            }
        };
    }
    match rt::pid::signal_koid(pidd, sig as u32, p.koid) {
        Ok(_) => 0,
        // (over, and not yet waited for by this process: the server may have let it go)
        Err(_) if over && child_pid.is_some() => 0,
        Err(e) => {
            errno::set(kill_errno(e));
            -1
        }
    }
}

/// `struct rusage` is 144 bytes (two `timeval`s and 14 `long`s); nothing is accounted, so it is all zero.
const RUSAGE_BYTES: usize = 144;

#[no_mangle]
pub unsafe extern "C" fn wait4(
    pid: c_int,
    status: *mut c_int,
    options: c_int,
    ru: *mut c_void,
) -> c_int {
    // (no entry of its own, here and in `wait3` and `wait`: `waitpid`'s end is the call's)
    let r = waitpid(pid, status, options);
    if r > 0 && !ru.is_null() {
        core::ptr::write_bytes(ru as *mut u8, 0, RUSAGE_BYTES);
    }
    r
}

#[no_mangle]
pub unsafe extern "C" fn wait3(status: *mut c_int, options: c_int, ru: *mut c_void) -> c_int {
    wait4(-1, status, options, ru)
}

#[no_mangle]
pub unsafe extern "C" fn wait(status: *mut c_int) -> c_int {
    waitpid(-1, status, 0)
}

#[no_mangle]
pub extern "C" fn kill(pid: c_int, sig: c_int) -> c_int {
    let _entry = crate::sig::enter();
    kill_pid(pid, sig)
}

// ---- system and popen: the command goes to the compat shell (BusyBox `hush`, work item T139) ----

/// Start `busybox hush -c cmd` with the descriptors `actions` makes of the caller's (as `posix_spawn` with those file actions would).
unsafe fn start_shell(cmd: *const c_char, actions: &[Action]) -> Result<(u64, c_int), c_int> {
    let line = CStr::from_ptr(cmd).to_bytes().to_vec();
    let argv: Vec<Vec<u8>> =
        alloc::vec![b"busybox".to_vec(), b"hush".to_vec(), b"-c".to_vec(), line];
    let passing = passing_for(Some(actions))?;
    let env = current_env();
    let (h, pid) = start(b"busybox", &argv, &env, passing, Unsent(0))?;
    Ok((h, pid))
}

/// `system`: run the command with `hush` and wait; a null command asks whether there is a shell (there is, if this program may
/// start programs).
#[no_mangle]
pub unsafe extern "C" fn system(cmd: *const c_char) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    if cmd.is_null() {
        return c_int::from(SPAWN_CH.load(Ordering::Relaxed) != 0);
    }
    match start_shell(cmd, &[]) {
        Ok((h, pid)) => {
            let (pid, _) = adopt_child(pid, h);
            let mut status = 0;
            if waitpid(pid, &mut status, 0) < 0 {
                return -1;
            }
            status
        }
        Err(e) => {
            errno::set(e);
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn popen(cmd: *const c_char, mode: *const c_char) -> *mut c_void {
    let _entry = crate::sig::enter();
    let read = match CStr::from_ptr(mode).to_bytes().first() {
        Some(b'r') => true,
        Some(b'w') => false,
        _ => {
            errno::set(22);
            return core::ptr::null_mut();
        }
    };
    let mut fds = [0 as c_int; 2];
    if crate::fd::pipe(fds.as_mut_ptr()) != 0 {
        return core::ptr::null_mut();
    }
    // reading: the shell writes into the pipe (its stdout); writing: it reads from it (its stdin)
    let (mine, theirs) = if read {
        (fds[0], fds[1])
    } else {
        (fds[1], fds[0])
    };
    // (this end is ours alone: a program started later does not get it)
    crate::fd::fcntl(mine, 2, 1);
    // the shell's own end is the pipe's other end on its standard output (reading) or input (writing); the number it was made at is closed for it
    let target = if read { 1 } else { 0 };
    let mut actions = alloc::vec![Action::Dup2(theirs, target)];
    if theirs != target {
        actions.push(Action::Close(theirs));
    }
    let started = start_shell(cmd, &actions);
    crate::fd::close(theirs);
    match started {
        Ok((h, pid)) => {
            let (pid, _) = adopt_child(pid, h);
            let f = crate::file::fdopen(mine, mode);
            if f.is_null() {
                crate::fd::close(mine);
                return core::ptr::null_mut();
            }
            // the shell's pid rides in the stream, as musl's `pipe_pid`: no list, no count
            (*f).popen_pid = pid;
            f as *mut c_void
        }
        Err(e) => {
            crate::fd::close(mine);
            errno::set(e);
            core::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn pclose(f: *mut c_void) -> c_int {
    let _entry = crate::sig::enter();
    let pid = {
        let file = f as *mut crate::file::File;
        let mut rec = crate::file::Hold::new();
        let pid = match rec.take(file) {
            Ok(_held) => (*file).popen_pid,
            Err(e) => {
                errno::set(e);
                return -1;
            }
        };
        pid
    };
    if pid == 0 {
        errno::set(22);
        return -1;
    }
    crate::file::fclose(f as *mut crate::file::File);
    let mut status = 0;
    if waitpid(pid, &mut status, 0) < 0 {
        return -1;
    }
    status
}
