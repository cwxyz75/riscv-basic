//! `poll`, `select` and Linux's epoll (EPL1, OD280) over a port that outlives the call.
//!
//! **A [`Set`]** is a port, what is registered in it and the bindings that watch it. An epoll descriptor owns one; a thread that calls
//! `poll` keeps one in its control block. A registration names an open descriptor (by a weak reference: the last `close` ends it) and
//! what is asked of it; its bindings are level-triggered (`EPOLLET`'s edge-triggered, below), so a look at the set is one
//! `port_wait_many`, whatever the number registered. `poll` binds and unbinds only the difference from its last call ([`waitcore::bindset`]). Which signals are bound and what they mean
//! is `sockshim`'s: never one that would be ready with nothing to report.
//!
//! **What no signal tells** (a socket gets or gives up its endpoint, `shutdown`) is told by the object to
//! the sets that watch it ([`Watchers`]): a mark in the set and a ring of the set's own event, which its port binds (no memory is
//! needed to ring it, so a change is never lost for want of some). What is true with no signal at all (a reset
//! connection, a datagram socket's room) is kept in `State::always` and reported without one.
//!
//! **`EPOLLET`** (EPL3). The registration's bindings are the kernel's `EDGE` ones, so an assertion (a write that arrives, a level
//! that rises) is one packet, and the report is what is true when it is looked at, as Linux's. What no binding will say (true at
//! `EPOLL_CTL_ADD` or `MOD` with no signal up, a `shutdown`, a report that did not fit) is kept in `State::due` until it is told,
//! once. A binding made while its signal is up reports it itself, so a look that has just made one leaves the report to it.
//! `EPOLLONESHOT` is the set's own (the bindings are unbound until `MOD`), with or without `EPOLLET`: the kernel's `port_rearm`
//! does not report the level, and Linux's `MOD` does.
//!
//! **What a wait costs** does not grow with the number registered: the port gives its ready bindings at a constant cost each, and of
//! `State::due` and `State::always` only as many are taken, in turn, as there is room to report ([`Turn`];
//! `__os_epoll_looked` counts them, `ctest pollmany`).
//!
//! **Signals.** A set's port also binds, edge-triggered, what there is to hear beside its descriptors (the process server's connection when
//! there is no signal thread; with no server, the children) and a bell for a child started by another thread: a thread asleep on its set is
//! woken, records what happened and runs the handler.
//!
//! **Locks.** `Set::state`, one per set: the registrations and bindings; held over binds and looks, never over a wait, a handler or a
//! request to a server. Taken before it: nothing. Taken while it is held: a socket's `shared` lock and its stream's notes,
//! `spawn`'s `CHILDREN` (to bind a new child), `Set::dirty`. `Set::dirty`, one per set, a leaf: the marks, taken
//! by whoever changes a watched object.

use crate::errno;
use crate::fd::{Entry, Stream};
use crate::fdkinds::Special;
use crate::socket::{SockObj, SockRef};
use crate::sync::Mutex;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::ffi::c_int;
use core::mem::ManuallyDrop;
use core::sync::atomic::{AtomicU64, Ordering};
use rt::abi::port_flags;
use rt::abi::signals as sg;
use rt::abi::status::Status;
use rt::sys;
use sockshim::errno::*;
use sockshim::{POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, POLLRDNORM, POLLWRNORM};
use waitcore::bindset::{Bindings, Watch, OWN_KEYS};
use waitcore::Bound;

const EPERM: c_int = 1;
const EEXIST: c_int = 17;
const ENOENT: c_int = 2;
const EFAULT: c_int = 14;

const NEVER: u64 = u64::MAX;

/// The port keys a set uses for itself (the bindings' keys are below [`OWN_KEYS`]).
const KEY_DIRTY: u64 = OWN_KEYS;
/// The bit of a set's event that says something was marked.
const MARKED: u32 = 1 << 24;
const KEY_CHANNEL: u64 = OWN_KEYS | 1;
const KEY_BELL: u64 = OWN_KEYS | 2;
/// The keys of a [`NameWait`]'s slots (up to eight), on the thread's sleep port.
const KEY_WATCH: u64 = OWN_KEYS | 16;
/// A child's handle: the low bits are its number.
const KEY_CHILD: u64 = 1 << 63;

/// A number no other open description of this process has had.
pub fn next_uid() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The registrations a wait has looked at, since the program started.
static LOOKED: AtomicU64 = AtomicU64::new(0);

/// [`LOOKED`], for the check that a wait's cost does not grow with the number registered (`ctest pollmany`).
#[no_mangle]
pub extern "C" fn __os_epoll_looked() -> u64 {
    LOOKED.load(Ordering::Relaxed)
}

/// What an open descriptor is to a look: what is true of it now, what of that is true with no signal at all, and what to watch.
#[derive(Default)]
pub struct Look {
    pub now: i16,
    pub always: i16,
    pub watch: Vec<Watch>,
    /// An edge look of a stream socket end (a pipe, a `socketpair`): the bytes ever queued to it and ever taken from its peer, read **before** the signals. A rise of
    /// READABLE or WRITABLE that these have not moved since the registration last told it is the end of a read's or a write's own claim (IPK2: READABLE is down while a
    /// read holds bytes out and rises at its commit), which is no new event, as Linux's is none.
    pub marks: Option<(u64, u64)>,
}

/// What a look of one registration found: what is true, whether a binding made by it will say so, and the stream's [`Look::marks`].
type Seen = (i16, bool, Option<(u64, u64)>);

/// The sets to tell of a change no signal tells of. Lives in the object, under a lock of the object's.
#[derive(Default)]
pub struct Watchers(Vec<Weak<Set>>);

impl Watchers {
    pub const fn new() -> Self {
        Watchers(Vec::new())
    }

    pub fn add(&mut self, set: &Weak<Set>) {
        self.0.retain(|w| w.strong_count() > 0);
        if !self.0.iter().any(|w| w.ptr_eq(set)) {
            self.0.push(set.clone());
        }
    }

    /// The sets as they are, to be told with no lock of the object's held ([`tell`]).
    pub fn list(&self) -> Vec<Weak<Set>> {
        self.0.clone()
    }
}

/// Tell each of `sets` that the object `uid` changed; `news`: it is a change an `EPOLLET` registration is told of (not a description's flags being shared, which only keeps true what was).
pub fn tell(sets: Vec<Weak<Set>>, uid: u64, news: bool) {
    for s in sets.iter().filter_map(Weak::upgrade) {
        s.mark(uid, news);
    }
}

#[derive(Clone)]
enum Desc {
    Stream(Weak<Stream>),
    Socket(Weak<SockObj>),
    Unix(Weak<crate::unix::UnixObj>),
    Special(Weak<Special>),
}

/// A description held for the length of a look.
enum Held {
    Stream(Arc<Stream>),
    Socket(SockRef),
    Unix(crate::unix::UnixRef),
    Special(Arc<Special>),
}

impl Desc {
    fn hold(&self) -> Option<Held> {
        match self {
            Desc::Stream(s) => s.upgrade().map(Held::Stream),
            Desc::Socket(s) => s.upgrade().map(Held::Socket),
            Desc::Unix(s) => s.upgrade().map(Held::Unix),
            Desc::Special(s) => s.upgrade().map(Held::Special),
        }
    }
}

impl Held {
    fn look(&self, want: i16, edge: bool) -> Result<Look, c_int> {
        match self {
            Held::Stream(s) => Ok(s.look(want, edge)),
            Held::Socket(s) => crate::socket::look(s, want, edge),
            Held::Unix(s) => crate::unix::look(s, want, edge),
            Held::Special(s) => Ok(s.look(want)),
        }
    }

    fn watched_by(&self, set: &Weak<Set>) {
        match self {
            Held::Stream(s) => s.watch(set),
            Held::Socket(s) => s.watch(set),
            Held::Unix(s) => s.watch(set),
            Held::Special(s) => s.watch(set),
        }
    }
}

/// The description's number and, in an epoll set, the descriptor it was added as (`poll`'s: -1).
type Id = (u64, c_int);

struct Reg {
    desc: Desc,
    /// What is asked: `poll`'s bits, or epoll's with its flags.
    events: u32,
    data: u64,
    /// False once a `EPOLLONESHOT` registration has reported, until it is modified.
    armed: bool,
    /// An edge-triggered registration has been told the hangup. It never rises again: the kernel's PEER_CLOSED falls while a read holds a stream's last bytes and
    /// rises when it ends (SYSCALLS, "the two sections": asserted again, an EDGE binding fires once more), which is no new event, as Linux's is none: the
    /// edge is reported with the hangup left out, and not at all when that is all there is.
    hung_up: bool,
    /// What the registration was last told (edge registrations): after the hangup nothing it was told is told again.
    told: i16,
    /// The marks of the look that last told POLLIN, and POLLOUT (edge registrations of stream ends; see [`Look::marks`]): the same count again is no new event.
    seen_in: Option<u64>,
    seen_out: Option<u64>,
    /// For an edge registration of a signalfd, by thread: when the newest signal sent to that thread alone that it was told of was sent.
    own_told: BTreeMap<usize, u64>,
}

impl Reg {
    /// `EPOLLET` (never `poll`'s, whose bits are the low ones).
    fn edge(&self) -> bool {
        self.events & EPOLLET != 0
    }

    fn want(&self) -> i16 {
        let w = (self.events & 0xffff) as i16;
        let mut n = w;
        if w & POLLRDNORM != 0 {
            n |= POLLIN;
        }
        if w & POLLWRNORM != 0 {
            n |= POLLOUT;
        }
        n
    }
}

struct State {
    regs: BTreeMap<Id, Reg>,
    binds: Bindings<Id>,
    /// Level registrations with something to report that no binding will say, for as long as it is true.
    always: BTreeSet<Id>,
    /// Edge registrations with something no binding will say, until it has been told.
    due: BTreeSet<Id>,
    /// Where the next turns through `always` and `due` begin.
    after: Id,
    due_after: Id,
    channel: bool,
    bell: bool,
    /// The children below this number are bound.
    children: u64,
    /// Dead registrations are looked for when this many are reached.
    prune_at: usize,
    /// Descriptions taken hold of during a look, to be let go with no lock held (the last reference closes a socket, which talks to
    /// the stack).
    garbage: Vec<Held>,
}

impl State {
    const fn new() -> State {
        State {
            regs: BTreeMap::new(),
            binds: Bindings::new(),
            always: BTreeSet::new(),
            due: BTreeSet::new(),
            after: (0, 0),
            due_after: (0, 0),
            channel: false,
            bell: false,
            children: 0,
            prune_at: 8,
            garbage: Vec::new(),
        }
    }

    fn remove(&mut self, port: u64, id: Id) -> bool {
        self.unbind(port, id);
        self.regs.remove(&id).is_some()
    }

    /// Give up what watches `id` and what it was still to be told.
    fn unbind(&mut self, port: u64, id: Id) {
        self.binds.remove(id, |key| {
            sys::port_unbind(port, key);
        });
        self.always.remove(&id);
        self.due.remove(&id);
    }

    fn is_edge(&self, id: &Id) -> bool {
        self.regs.get(id).is_some_and(Reg::edge)
    }

    /// Look at registration `id` and make its bindings (and a level one's place in `always`) what it needs now: what is true of it,
    /// and whether a binding was made whose signal is already up (the port will say so); `None` if it is not armed or its
    /// descriptor is gone (then so is it).
    fn refresh(&mut self, port: u64, id: Id) -> Result<Option<Seen>, c_int> {
        let Some(reg) = self.regs.get(&id) else {
            return Ok(None);
        };
        if !reg.armed {
            return Ok(None);
        }
        let want = reg.want();
        let edge = reg.edge();
        let flags = if edge { port_flags::EDGE } else { 0 };
        let Some(held) = reg.desc.hold() else {
            self.remove(port, id);
            return Ok(None);
        };
        let look = held.look(want, edge);
        self.garbage.push(held);
        let look = look?;
        let mut up = false;
        self.binds
            .set(
                id,
                &look.watch,
                |key, w| {
                    // (a watch that says `edge` is bound EDGE whatever the registration is: a record's change bits, each commit a packet; see the arming protocol on
                    // `unix::UnixObj::change_binding`. Never inferred from the bits: other objects use bits 24 and 25 for their own signals)
                    let change = w.edge;
                    let flags = if change { port_flags::EDGE } else { flags };
                    let r = sys::port_bind_flags(port, w.object, w.mask, key, flags).status();
                    let made = bound(r);
                    // (read after the bind: a signal up now was up at it or has risen since, and either way the binding lists it)
                    if (edge || change) && matches!(made, Bound::Ok) {
                        up |= sys::object_signals(w.object).a1 as u32 & w.mask != 0;
                    }
                    made
                },
                |key| {
                    sys::port_unbind(port, key);
                },
            )
            .map_err(|_| ENOMEM)?;
        if !edge {
            if sockshim::reported(look.always, want) != 0 {
                self.always.insert(id);
            } else {
                self.always.remove(&id);
            }
        }
        Ok(Some((look.now, up, look.marks)))
    }

    /// [`State::refresh`] for a change no signal tells of (`news`: `EPOLL_CTL_ADD` and `MOD`, a `shutdown`, another endpoint): an
    /// edge registration with something to report that no new binding will say keeps it until it is told.
    fn arm(&mut self, port: u64, id: Id, news: bool) -> Result<(), c_int> {
        if let Some((now, up, _)) = self.refresh(port, id)? {
            if news && !up {
                if let Some(reg) = self.regs.get(&id) {
                    if reg.edge() && sockshim::reported(now, reg.want()) != 0 {
                        self.due.insert(id);
                    }
                }
            }
        }
        Ok(())
    }

    /// The signalfd registrations that a signal sent to the calling thread alone makes readable, which no event says. An edge one is named
    /// while such a signal was sent after what this thread was last told of it ([`State::told_own`]). A thread with none looks at nothing.
    fn own_signals(&mut self) -> Vec<Id> {
        let mut out = Vec::new();
        if crate::sig::own_pending() == 0 {
            return out;
        }
        let garbage = &mut self.garbage;
        for (id, reg) in &self.regs {
            let Desc::Special(s) = &reg.desc else {
                continue;
            };
            if !reg.armed || reg.want() & POLLIN == 0 {
                continue;
            }
            let Some(s) = s.upgrade() else { continue };
            let (thread, newest) = crate::sig::own_newest(s.signal_mask().unwrap_or((0, 0)));
            garbage.push(Held::Special(s));
            let told = reg.own_told.get(&thread).copied().unwrap_or(0);
            if newest > if reg.edge() { told } else { 0 } {
                out.push(*id);
            }
        }
        out
    }

    /// Registration `id` is being reported to the calling thread: what was sent to it alone is told with it.
    fn told_own(&mut self, id: Id) {
        let Some(reg) = self.regs.get_mut(&id) else {
            return;
        };
        let Desc::Special(s) = &reg.desc else {
            return;
        };
        let Some(s) = s.upgrade() else { return };
        if let (true, Some(mask)) = (reg.edge(), s.signal_mask()) {
            let (thread, newest) = crate::sig::own_newest(mask);
            if newest != 0 {
                reg.own_told.insert(thread, newest);
            }
        }
        self.garbage.push(Held::Special(s));
    }

    fn prune(&mut self, port: u64) {
        if self.regs.len() < self.prune_at {
            return;
        }
        let dead: Vec<Id> = self
            .regs
            .iter()
            .filter(|(_, r)| match &r.desc {
                Desc::Stream(s) => s.strong_count() == 0,
                Desc::Socket(s) => s.strong_count() == 0,
                Desc::Unix(s) => s.strong_count() == 0,
                Desc::Special(s) => s.strong_count() == 0,
            })
            .map(|(&id, _)| id)
            .collect();
        for id in dead {
            self.remove(port, id);
        }
        self.prune_at = 2 * self.regs.len() + 8;
    }
}

fn bound(status: Option<Status>) -> Bound {
    match status {
        Some(Status::Ok) => Bound::Ok,
        Some(Status::NoMemory | Status::Quota) => Bound::NoRoom,
        _ => Bound::Gone,
    }
}

/// One turn through a set of registrations, from just past `start` round to it, taken one at a time: it costs what it reaches.
/// The set may change between steps.
struct Turn {
    start: Id,
    from: core::ops::Bound<Id>,
    wrapped: bool,
}

impl Turn {
    fn new(start: Id) -> Turn {
        Turn {
            start,
            from: core::ops::Bound::Excluded(start),
            wrapped: false,
        }
    }

    fn next(&mut self, set: &BTreeSet<Id>) -> Option<Id> {
        use core::ops::Bound::{Excluded, Included, Unbounded};
        if !self.wrapped {
            if let Some(&id) = set.range((self.from, Unbounded)).next() {
                self.from = Excluded(id);
                return Some(id);
            }
            self.wrapped = true;
            self.from = Unbounded;
        }
        let id = *set.range((self.from, Included(self.start))).next()?;
        self.from = Excluded(id);
        Some(id)
    }
}

pub struct Set {
    /// 0: there is none (a `fork` child that could not make one again).
    port: AtomicU64,
    /// The event rung when something is marked, bound in the port edge-triggered.
    event: AtomicU64,
    /// [`FORKS`] when the port was made: the port of another generation is the parent's, and nothing is queued to it.
    forks: AtomicU64,
    state: Mutex<State>,
    /// The descriptions that changed with no signal to say so, and whether an edge registration is told.
    dirty: Mutex<BTreeMap<u64, bool>>,
    /// What a sleep of [`EdgeWait`] or [`NameWait`] has bound on the port, by slot: `(object, mask, edge)`.
    slots: Mutex<[Option<(u64, u32, bool)>; 8]>,
}

/// A port and the event bound in it for the marks.
fn open() -> Result<(u64, u64), c_int> {
    let p = sys::port_create();
    if p.status != 0 {
        return Err(ENOMEM);
    }
    let port = p.a1 as u64;
    let e = sys::event_create();
    if e.status != 0 {
        sys::handle_close(port);
        return Err(ENOMEM);
    }
    let event = e.a1 as u64;
    if sys::port_bind_flags(port, event, MARKED, KEY_DIRTY, port_flags::EDGE).status != 0 {
        sys::handle_close(event);
        sys::handle_close(port);
        return Err(ENOMEM);
    }
    Ok((port, event))
}

/// What [`Set::collect`] answers: what was found, whether a report was left to a binding, whether a handler ran in the look.
type Collected = (Vec<(u64, i16)>, bool, bool);

impl Set {
    fn new() -> Result<Arc<Set>, c_int> {
        let (port, event) = open()?;
        Ok(Arc::new(Set {
            port: AtomicU64::new(port),
            event: AtomicU64::new(event),
            forks: AtomicU64::new(FORKS.load(Ordering::Relaxed)),
            state: Mutex::new(State::new()),
            dirty: Mutex::new(BTreeMap::new()),
            slots: Mutex::new([None; 8]),
        }))
    }

    fn port(&self) -> u64 {
        self.port.load(Ordering::Acquire)
    }

    /// Make slot `slot` (0 to 7) of the port's sleep watch `item` (`(object, mask, edge)`; `None`: nothing): bound edge-triggered (every assertion after it is a packet that stays,
    /// whatever the level does meanwhile) or as a level. What the slot already has is left bound as it is (no report is made again); a different one is unbound first.
    fn slot_set(&self, slot: usize, item: Option<(u64, u32, bool)>) -> Result<(), c_int> {
        let mut cur = self.slots.lock();
        if cur[slot] == item {
            return Ok(());
        }
        if cur[slot].take().is_some() {
            sys::port_unbind(self.port(), KEY_WATCH + slot as u64);
        }
        if let Some((object, mask, edge)) = item {
            let flags = if edge { port_flags::EDGE } else { 0 };
            if sys::port_bind_flags(self.port(), object, mask, KEY_WATCH + slot as u64, flags)
                .status
                != 0
            {
                return Err(ENOMEM);
            }
            cur[slot] = item;
        }
        Ok(())
    }

    /// Unbind every slot (a sleep is over, or one that was left by a `longjmp` is found).
    fn slots_reset(&self) {
        let mut cur = self.slots.lock();
        for (i, c) in cur.iter_mut().enumerate() {
            if c.take().is_some() {
                sys::port_unbind(self.port(), KEY_WATCH + i as u64);
            }
        }
    }

    /// Sleep until a packet of a slot, the deadline (`EAGAIN`), or a handler that ran (`EINTR` if it has no `SA_RESTART`, or the caller looks again: `Ok`; the handler may have used
    /// this port and taken the packet that was ours).
    ///
    /// Takes the set by pointer, not by reference: a handler that forks leaves the **child** with this set given up (`fork_child`), so no reference to it is held across `deliver`, and
    /// after a handler has run nothing of it is used (the return value is all the caller gets, and its `NameWait` knows the set has gone by [`FORKS`]).
    ///
    /// # Safety
    /// `this` is the thread's sleep set, alive at the call.
    unsafe fn slots_sleep(this: *const Set, deadline: u64, restart: bool) -> Result<(), c_int> {
        loop {
            // SAFETY: alive here (see above); the reference ends before `deliver`.
            unsafe { &*this }.bind_sources()?;
            let delivered = crate::sig::deliver();
            if delivered.ran {
                return if restart && delivered.restart {
                    Ok(())
                } else {
                    Err(EINTR)
                };
            }
            if crate::cancel::interrupts() {
                return Err(EINTR);
            }
            // SAFETY: no handler ran, so no fork gave the set up.
            let this = unsafe { &*this };
            // (with no way to hear of a signal the wait does not sleep: a last look, and `ENOMEM`)
            let cannot = deadline != 0 && crate::sig::cannot_hear();
            let until = if cannot { 0 } else { deadline };
            let mut packets = [rt::PortPacket::default(); 8];
            let r = sys::port_wait_many_c(crate::sig::poke(), this.port(), &mut packets, until);
            match r.status() {
                Some(Status::Ok) => {
                    if packets[..r.a1]
                        .iter()
                        .any(|p| (KEY_WATCH..KEY_WATCH + 8).contains(&p.key))
                    {
                        return Ok(());
                    }
                    // (a packet that is not a slot's is not ours to take, and the deadline is the call's whatever else the port says)
                    if deadline != NEVER && sys::clock_get() >= deadline {
                        return Err(EAGAIN);
                    }
                }
                Some(Status::TimedOut) => {
                    if cannot {
                        return Err(ENOMEM);
                    }
                    if deadline != NEVER && sys::clock_get() >= deadline {
                        return Err(EAGAIN);
                    }
                }
                Some(Status::Interrupted) => {}
                _ => return Err(ENOMEM),
            }
        }
    }

    fn mark(&self, uid: u64, news: bool) {
        if self.forks.load(Ordering::Relaxed) != FORKS.load(Ordering::Relaxed) {
            return;
        }
        *self.dirty.lock().entry(uid).or_insert(false) |= news;
        self.ring();
    }

    /// Wake a thread that waits on the set, to look at what it holds.
    fn ring(&self) {
        sys::object_signal(self.event.load(Ordering::Acquire), 0, MARKED);
    }

    /// Look again at what was marked. Under the state's lock. What could not be looked at stays marked.
    fn take_marks(&self, st: &mut State) -> Result<(), c_int> {
        let mut uids = core::mem::take(&mut *self.dirty.lock());
        while let Some((&uid, &news)) = uids.first_key_value() {
            let ids: Vec<Id> = st
                .regs
                .range((uid, c_int::MIN)..=(uid, c_int::MAX))
                .map(|(&id, _)| id)
                .collect();
            for id in ids {
                LOOKED.fetch_add(1, Ordering::Relaxed);
                if let Err(e) = st.arm(self.port(), id, news) {
                    let mut dirty = self.dirty.lock();
                    for (uid, news) in uids {
                        *dirty.entry(uid).or_insert(false) |= news;
                    }
                    return Err(e);
                }
            }
            uids.remove(&uid);
        }
        Ok(())
    }

    /// Bind what a sleeping thread must hear of beside its descriptors, if it is not bound yet. Costs no system call once it is.
    fn bind_sources(&self) -> Result<(), c_int> {
        let port = self.port();
        // (what the server says is the signal thread's to read, if it runs; with no server, the children are asked themselves)
        let conn = crate::pids::conn();
        let channel = if crate::sigthread::running() { 0 } else { conn };
        let edge = |object: u64, mask: u32, key: u64| match bound(
            sys::port_bind_flags(port, object, mask, key, port_flags::EDGE).status(),
        ) {
            Bound::NoRoom => Err(ENOMEM),
            Bound::Ok | Bound::Gone => Ok(()),
        };
        let mut st = self.state.lock();
        if !st.channel && channel != 0 {
            edge(channel, crate::reactor::HEARS, KEY_CHANNEL)?;
            st.channel = true;
        }
        // (with one thread, nobody starts a child while it sleeps)
        if !st.bell && !crate::thread::single_threaded() {
            let bell = crate::reactor::bell().ok_or(ENOMEM)?;
            edge(bell, crate::reactor::BELL, KEY_BELL)?;
            st.bell = true;
        }
        let next = crate::spawn::next_child();
        if conn == 0 && st.children < next {
            let mut result = Ok(());
            crate::spawn::running_children(st.children, |child, h| {
                if result.is_ok() {
                    result = edge(
                        h,
                        sg::TERMINATED | sg::STOPPED | sg::RESUMED,
                        KEY_CHILD | child,
                    );
                }
            });
            result?;
            st.children = next;
        }
        Ok(())
    }

    /// One sleep, until `deadline` at the latest, and one look: what has something to report (at most `max` of them), each with what
    /// is true of it. `ONESHOT` registrations reported are disarmed. Empty: nothing, or what woke it was not a descriptor. The
    /// flags: a report was left to a binding the look made, which the port holds by now; a handler ran in the look ([`between_looks`]).
    fn collect(
        &self,
        deadline: u64,
        max: usize,
        ends: &dyn Fn(bool) -> bool,
    ) -> Result<Collected, c_int> {
        let port = self.port();
        let mut wait_until = deadline;
        let mut found = Vec::new();
        let own;
        // (each look, not only a description's first: a signalfd is heard of through its event, which a due timer's signal has not raised yet. With
        // no lock of the set's)
        crate::ptimer::catch_up();
        {
            let mut st = self.state.lock();
            let r = self.take_marks(&mut st);
            own = st.own_signals();
            if !st.always.is_empty() || !st.due.is_empty() || !own.is_empty() {
                wait_until = 0;
            }
            let garbage = core::mem::take(&mut st.garbage);
            drop(st);
            let ran = between_looks(|| drop(garbage)).1;
            r?;
            // (nothing of the set is used after a handler: it may have forked)
            if ends(ran) {
                return Ok((found, false, true));
            }
        }
        // (with no way to hear of a signal the wait does not sleep: what is ready now, or `ENOMEM`)
        let cannot = wait_until != 0 && crate::sig::cannot_hear();
        if cannot {
            wait_until = 0;
        }
        // the port's ready bindings, in batches until one comes round again (a level one goes to the back as it is told)
        let mut keys: Vec<u64> = Vec::new();
        let mut seen: BTreeSet<u64> = BTreeSet::new();
        let mut signals = false;
        let mut children: Vec<u64> = Vec::new();
        loop {
            let mut packets = [rt::PortPacket::default(); rt::abi::limits::PORT_PACKETS_MAX];
            let cap = max.saturating_sub(keys.len()).min(packets.len()).max(1);
            // (a look that does not sleep takes what the port has whatever is pending: the poke word would end it with nothing)
            let r = if wait_until == 0 {
                sys::port_wait_many(port, &mut packets[..cap], 0)
            } else {
                sys::port_wait_many_c(crate::sig::poke(), port, &mut packets[..cap], wait_until)
            };
            match r.status() {
                Some(Status::Ok) => {}
                // (a signal ended the sleep: what is ready already is still answered, so it is looked for before the handler's `EINTR`)
                Some(Status::Interrupted) if wait_until != 0 => {
                    wait_until = 0;
                    continue;
                }
                Some(Status::TimedOut | Status::Interrupted) => break,
                // (what was taken before the failure is not thrown away: an edge is told once)
                _ if !keys.is_empty() || signals || !children.is_empty() => break,
                Some(Status::NoMemory | Status::Quota) => return Err(ENOMEM),
                _ => return Err(EBADF),
            }
            wait_until = 0;
            // (a packet of the set's own takes a place in the batch but names no descriptor)
            let (mut fresh, mut own) = (false, false);
            for p in &packets[..r.a1] {
                own |= p.key >= OWN_KEYS;
                match p.key {
                    KEY_DIRTY | KEY_BELL => {}
                    KEY_CHANNEL => signals = true,
                    // (never bound on this port; one that is found is let go of, so that it cannot keep the port ready)
                    k if (KEY_WATCH..KEY_WATCH + 8).contains(&k) => {
                        sys::port_unbind(port, k);
                    }
                    k if k & KEY_CHILD != 0 => children.push(k & !KEY_CHILD),
                    k => {
                        if seen.insert(k) {
                            keys.push(k);
                            fresh = true;
                        }
                    }
                }
            }
            // (the set's own are edge-triggered, so each comes once: a batch that had one is followed by another)
            if r.a1 < cap || !(fresh || own) || keys.len() >= max {
                break;
            }
        }
        // (with no lock of the set's: recording takes the library's)
        if signals {
            crate::reactor::drain();
        }
        for child in children {
            crate::spawn::scan_child(child);
        }
        let mut st = self.state.lock();
        let r = self.report(&mut st, (&own, &keys), max, &mut found);
        let garbage = core::mem::take(&mut st.garbage);
        drop(st);
        let ran = between_looks(|| drop(garbage)).1;
        match r {
            Ok(false) if cannot && found.is_empty() => Err(ENOMEM),
            r => r.map(|again| (found, again, ends(ran))),
        }
    }

    /// The report of a look: the edges no binding will say, the owners of `keys`, then what is true with no signal; of the first
    /// and last no more than there is room for. Under the state's lock. True: a report was left to a binding this look made.
    fn report(
        &self,
        st: &mut State,
        (own, keys): (&[Id], &[u64]),
        max: usize,
        found: &mut Vec<(u64, i16)>,
    ) -> Result<bool, c_int> {
        // (an error is the look's answer only if it found nothing: what it has found is not thrown away)
        let mut result = self.take_marks(st);
        let mut again = false;
        let mut taken: BTreeSet<Id> = BTreeSet::new();
        let mut note = |r: Result<bool, c_int>| match r {
            Ok(left) => again |= left,
            Err(e) => result = Err(e),
        };
        let mut turn = Turn::new(st.due_after);
        while found.len() < max {
            let Some(id) = turn.next(&st.due) else {
                break;
            };
            st.due_after = id;
            taken.insert(id);
            note(self.tell_one(st, id, found));
        }
        for &id in own {
            if found.len() < max && taken.insert(id) {
                note(self.tell_one(st, id, found));
            }
        }
        for &k in keys {
            let Some(id) = st.binds.owner(k) else {
                continue;
            };
            if !taken.insert(id) {
                continue;
            }
            // (a level one that does not fit is told again by its binding; an edge's packet is taken, so it is kept)
            if found.len() < max {
                note(self.tell_one(st, id, found));
            } else if st.is_edge(&id) {
                st.due.insert(id);
            }
        }
        let mut turn = Turn::new(st.after);
        while found.len() < max {
            let Some(id) = turn.next(&st.always) else {
                break;
            };
            if taken.insert(id) {
                note(self.tell_one(st, id, found));
            }
        }
        // (another waiter is told of the edges that did not fit, as Linux wakes the next)
        if !st.due.is_empty() {
            self.ring();
        }
        if found.is_empty() {
            result.map(|()| again)
        } else {
            Ok(false)
        }
    }

    /// Look at registration `id` and report it if it has something to say. True: a binding the look made will say it.
    fn tell_one(&self, st: &mut State, id: Id, found: &mut Vec<(u64, i16)>) -> Result<bool, c_int> {
        LOOKED.fetch_add(1, Ordering::Relaxed);
        let port = self.port();
        let edge = st.is_edge(&id);
        let (now, up, marks) = match st.refresh(port, id) {
            Ok(Some(seen)) => seen,
            Ok(None) => return Ok(false),
            Err(e) => {
                if edge {
                    st.due.insert(id);
                }
                return Err(e);
            }
        };
        if edge {
            st.due.remove(&id);
            if up {
                return Ok(true);
            }
        }
        let Some(reg) = st.regs.get_mut(&id) else {
            return Ok(false);
        };
        let mut told = sockshim::reported(now, reg.want());
        if edge {
            // (after the hangup the peer is gone and nothing new can arrive: what was told is not told again, whatever the kind of descriptor derives from the
            // kernel's re-asserted PEER_CLOSED; only a bit not told before, an error, is)
            if reg.hung_up {
                told &= !reg.told;
            }
            reg.told |= told;
            if reg.told & POLLHUP != 0 {
                reg.hung_up = true;
            }
            // (a rise of READABLE or WRITABLE that the stream's counts have not moved since the bit was told is the end of a read's or a write's claim: no event.
            // Nothing else to tell with it, no event; with another bit new, or a count that moved, all that is true is told)
            if let Some((inflow, outflow)) = marks {
                let fresh = told & !(POLLIN | POLLOUT) != 0
                    || (told & POLLIN != 0 && reg.seen_in != Some(inflow))
                    || (told & POLLOUT != 0 && reg.seen_out != Some(outflow));
                if !fresh {
                    told = 0;
                } else {
                    if told & POLLIN != 0 {
                        reg.seen_in = Some(inflow);
                    }
                    if told & POLLOUT != 0 {
                        reg.seen_out = Some(outflow);
                    }
                }
            }
        }
        if told == 0 {
            return Ok(false);
        }
        // (`poll` filters what is true by each entry's own request; an epoll set by the registration's)
        let out = if id.1 < 0 {
            (id.0, now)
        } else {
            (reg.data, told)
        };
        let oneshot = id.1 >= 0 && reg.events & EPOLLONESHOT != 0;
        if st.always.contains(&id) {
            st.after = id;
        }
        if oneshot {
            reg.armed = false;
            st.unbind(port, id);
        }
        st.told_own(id);
        found.push(out);
        Ok(false)
    }

    /// Wait until something is to be told, a handler has run (`EINTR`) or `deadline` passes (0: look once). `interest` is run before
    /// each look. (A handler may use this set itself: one that runs here ends the call, so nothing is looked at after it.)
    ///
    /// The order is Linux's: what is ready is answered, with no handler run first (it runs as the call returns, or not at all where the
    /// call's mask is put back first and blocks it); else a handler that is due ends the call (`EINTR`); else the deadline does.
    /// `ready`: the caller has something to answer already, whatever this finds. `epoll`: a wait of `epoll_wait`'s, which with a
    /// deadline of 0 never says `EINTR`.
    ///
    /// Takes the set by pointer: a handler that forks leaves the **child** with the thread's set given up (`fork_child`), so no reference to it is held across `deliver`, and after a
    /// handler has run (`EINTR`) nothing of it is used.
    ///
    /// # Safety
    /// `this` is a set that is alive at the call.
    unsafe fn wait(
        this: *const Set,
        deadline: u64,
        max: usize,
        ready: bool,
        epoll: bool,
        mut interest: impl FnMut(&Set) -> Result<(), c_int>,
    ) -> Result<Vec<(u64, i16)>, c_int> {
        // (until handlers have been run once, a signal may be due that no wake-up will come for: the call's mask let it in)
        let mut delivered = false;
        let mut left = 0;
        let forks = FORKS.load(Ordering::Relaxed);
        // (a call that does not wait looks all the same after a handler, unless this is its `fork`'s child, which has no such set: what is
        // ready is answered)
        // (and is `EINTR` if that look finds nothing, as a handler of its own delivery would make it)
        let heard = core::cell::Cell::new(false);
        let ends = |ran: bool| {
            heard.set(heard.get() || ran);
            ran && (deadline != 0 || FORKS.load(Ordering::Relaxed) != forks)
        };
        loop {
            // (before anything that may sleep: from here a post sets the word the sleep looks at, or is seen by one of the two looks)
            let until = if !delivered && crate::sig::due() {
                0
            } else {
                deadline
            };
            if crate::cancel::interrupts() {
                return Err(EINTR);
            }
            // SAFETY: alive here (see above); the reference ends before `deliver`.
            let set = unsafe { &*this };
            let (asked, ran) = between_looks(|| {
                set.bind_sources()?;
                interest(set)
            });
            // (a handler that ran there ends the wait, and nothing of the set is used after it)
            if ends(ran) {
                return ended_by_handler(Vec::new(), ready || (epoll && deadline == 0));
            }
            asked?;
            let (found, again, ran) = set.collect(until, max, &ends)?;
            if ran {
                return ended_by_handler(found, ready || (epoll && deadline == 0));
            }
            if !found.is_empty() {
                return Ok(found);
            }
            // (a report was left to a binding the look made: it is taken before any handler is, a few times at most)
            if again && left < 3 {
                left += 1;
                continue;
            }
            // (neither a wait with an answer nor an `epoll_wait` that does not sleep says `EINTR`)
            if ready || (epoll && deadline == 0) {
                return Ok(found);
            }
            delivered = true;
            if crate::sig::deliver().ran || heard.get() || crate::cancel::interrupts() {
                return Err(EINTR);
            }
            if !again && (deadline == 0 || (deadline != NEVER && sys::clock_get() >= deadline)) {
                return Ok(found);
            }
        }
    }

    /// In a `fork` child: the port and its bindings are the parent's. A port of the child's own takes the registrations (those of
    /// sockets are gone with the sockets).
    fn rebuild(&self) {
        self.forks
            .store(FORKS.load(Ordering::Relaxed), Ordering::Relaxed);
        sys::handle_close(self.port());
        sys::handle_close(self.event.load(Ordering::Acquire));
        let (port, event) = open().unwrap_or((0, 0));
        self.port.store(port, Ordering::Release);
        self.event.store(event, Ordering::Release);
        self.dirty.lock().clear();
        let mut st = self.state.lock();
        st.binds.forget();
        st.always.clear();
        st.due.clear();
        st.channel = false;
        st.bell = false;
        st.children = 0;
        let ids: Vec<Id> = st.regs.keys().copied().collect();
        for id in ids {
            let _ = st.arm(port, id, true);
        }
        let garbage = core::mem::take(&mut st.garbage);
        drop(st);
        drop(garbage);
    }
}

impl Drop for Set {
    fn drop(&mut self) {
        sys::handle_close(*self.port.get_mut());
        sys::handle_close(*self.event.get_mut());
    }
}

/// A sleep for the next edge of one object that a signal's handler can end: slot 0 of a [`NameWait`]. Made before the caller looks at what the edge is about: an edge since then is not
/// missed.
pub struct EdgeWait {
    wait: NameWait,
    item: (u64, u32, bool),
}

impl EdgeWait {
    pub fn new(object: u64, mask: u32) -> Result<EdgeWait, c_int> {
        let wait = NameWait::new()?;
        let item = (object, mask, true);
        wait.set(0, Some(item))?;
        Ok(EdgeWait { wait, item })
    }

    /// Sleep until an edge has come, or a handler that the call goes on after has run (`Ok`: the caller looks again); `EINTR` if a handler without `SA_RESTART` ran first. The slot is
    /// bound again first: a handler may have made a wait of its own, which takes the thread's slots (a bit that is up at the bind is reported once, so nothing is missed).
    pub fn next(&self) -> Result<(), c_int> {
        self.wait.set(0, Some(self.item))?;
        self.wait.sleep(NEVER, true)
    }
}

/// The sleep of a receive that waits for a name (and of an eventfd write that waits for room), on **the calling thread's sleep port** (kept in its control block: a `longjmp` out of the
/// wait leaves nothing open, and a `fork` child gives it up), which holds nothing of `poll`'s registrations. Its bindings are slots, kept from pass to pass of one call and unbound when
/// the call is over; a thread that left by `longjmp` finds the slots unbound at its next wait.
///
/// **Nesting**: a handler that runs during a sleep may make a wait of its own, which takes the slots (it unbinds the outer wait's, and its drop unbinds its own). So every wait **binds its
/// slots again before each pass that looks and sleeps** (`set` is a no-op for a slot that has what is wanted, and a bit that is up at a fresh bind is reported once: a spurious pass at
/// worst), and a sleep that a handler interrupted returns, so that the pass is made again. See the arming protocol on `unix::UnixObj::change_watch`.
///
/// **A `fork` from a handler**: the child gives up the thread's set (`fork_child`), so the reference this holds (uncounted, as [`mine`]'s) is dangling there: the wait notes
/// [`FORKS`] when it begins and, if it has moved, never uses the old set again (the sleep that the handler interrupted answers as it would anywhere, `EINTR` or `Ok`, without touching the set; a drop does nothing; a later `set` or `sleep` takes the child's own set).
///
/// **Cost**: the sleep set is a whole [`Set`], made at a thread's first such wait: a port, an event and its binding that this use does not need (one handle and two system calls), and the
/// signal channel and the running children bound a second time on its port (as the `poll` set's are). Paid once per waiting thread, not per wait.
pub struct NameWait {
    /// The thread's sleep set, kept by its control block (no count of this wait's own).
    set: core::cell::Cell<*const Set>,
    gen: core::cell::Cell<u64>,
}

impl NameWait {
    pub fn new() -> Result<NameWait, c_int> {
        let gen = FORKS.load(Ordering::Relaxed);
        let set = mine_sleep()?;
        set.slots_reset();
        Ok(NameWait {
            set: core::cell::Cell::new(Arc::as_ptr(&set)),
            gen: core::cell::Cell::new(gen),
        })
    }

    /// The set to use now: the one this wait began with, or (after a `fork` from a handler, in the child) the child's own.
    fn cur(&self) -> Result<&Set, c_int> {
        let gen = FORKS.load(Ordering::Relaxed);
        if self.gen.get() != gen {
            let set = mine_sleep()?;
            self.set.set(Arc::as_ptr(&set));
            self.gen.set(gen);
        }
        // SAFETY: the thread's sleep set, which its control block keeps until the thread ends or a `fork` child gives it up; the second case moves `FORKS`, which is looked at just above.
        Ok(unsafe { &*self.set.get() })
    }

    /// Slot `slot` watches `item` from now (see [`Set::slot_set`]).
    pub fn set(&self, slot: usize, item: Option<(u64, u32, bool)>) -> Result<(), c_int> {
        self.cur()?.slot_set(slot, item)
    }

    /// Sleep until a slot's packet (`Ok`), a handler ran that the call goes on after (`Ok`: the pass is made again), the deadline (`EAGAIN`) or a handler that ends the call (`EINTR`).
    pub fn sleep(&self, deadline: u64, restart: bool) -> Result<(), c_int> {
        let set = self.cur()? as *const Set;
        // SAFETY: the thread's sleep set, alive (`cur`).
        unsafe { Set::slots_sleep(set, deadline, restart) }
    }
}

impl Drop for NameWait {
    fn drop(&mut self) {
        // (a fork child has given up the set this wait began with)
        if self.gen.get() == FORKS.load(Ordering::Relaxed) {
            // SAFETY: as in `cur`.
            unsafe { &*self.set.get() }.slots_reset();
        }
    }
}

fn now_ms() -> u64 {
    sys::clock_get()
}

fn deadline_of(timeout_ms: c_int) -> u64 {
    match timeout_ms {
        0 => 0,
        t if t < 0 => NEVER,
        t => now_ms() + t as u64,
    }
}

fn fail(e: c_int) -> c_int {
    errno::set(e);
    -1
}

// ---------------------------------------------------------------------------------------------------- poll and select

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PollFd {
    pub fd: c_int,
    pub events: i16,
    pub revents: i16,
}

/// The calling thread's set: made at its first `poll` that has something to watch, kept in its control block until it ends.
/// `ManuallyDrop`: the block's reference stays the only one counted, so a `longjmp` out of a handler that ran during a `poll`
/// leaks nothing of the set.
fn mine() -> Result<ManuallyDrop<Arc<Set>>, c_int> {
    let slot = crate::thread::poll_slot().ok_or(ENOMEM)?;
    // SAFETY: the calling thread's own word, holding 0 or what `Arc::into_raw` gave here.
    unsafe {
        if *slot == 0 {
            *slot = Arc::into_raw(Set::new()?) as usize;
        }
        Ok(ManuallyDrop::new(Arc::from_raw(*slot as *const Set)))
    }
}

/// The calling thread's sleep set: its port holds the slots of [`NameWait`] and nothing of `poll`'s, made at the first wait, kept in the control block until the thread ends (or a `fork`
/// child gives it up). `ManuallyDrop`, as [`mine`]: a `longjmp` out of a wait leaks nothing of it.
fn mine_sleep() -> Result<ManuallyDrop<Arc<Set>>, c_int> {
    let slot = crate::thread::sleep_slot().ok_or(ENOMEM)?;
    // SAFETY: the calling thread's own word, holding 0 or what `Arc::into_raw` gave here.
    unsafe {
        if *slot == 0 {
            *slot = Arc::into_raw(Set::new()?) as usize;
        }
        Ok(ManuallyDrop::new(Arc::from_raw(*slot as *const Set)))
    }
}

/// The calling thread ends: its sets go.
pub fn retire_thread() {
    for slot in [crate::thread::poll_slot(), crate::thread::sleep_slot()] {
        let Some(slot) = slot else {
            continue;
        };
        // SAFETY: the calling thread's own word, holding 0 or what `Arc::into_raw` gave.
        let p = unsafe { core::mem::take(&mut *slot) };
        if p != 0 {
            // SAFETY: the control block's reference.
            drop(unsafe { Arc::from_raw(p as *const Set) });
        }
    }
}

/// How many `fork`s are between this process and the one the program started as.
static FORKS: AtomicU64 = AtomicU64::new(0);

/// How many times this process is a `fork` child's copy.
pub(crate) fn forks() -> u64 {
    FORKS.load(Ordering::Relaxed)
}

/// In a `fork` child: the forking thread's set is the parent's port, and is dropped; no set made before is told of anything.
pub fn fork_child() {
    FORKS.fetch_add(1, Ordering::Relaxed);
    retire_thread();
}

/// Give each of a `fork` child's epoll sets a port of its own.
pub fn rebuild(sets: Vec<Arc<Set>>) {
    for s in sets {
        s.rebuild();
    }
}

/// What a `poll`'s entries ask of one description.
struct Ask {
    desc: Desc,
    held: Held,
    events: i16,
}

/// A `poll`'s entries looked up: the descriptions to watch, each entry's (0: none), and how many are answered already.
struct Sorted {
    asks: BTreeMap<u64, Ask>,
    uids: Vec<u64>,
    at_once: usize,
}

/// Fill in what needs no set (closed descriptors, files) and gather the rest by description.
fn sort_out(list: &mut [PollFd]) -> Result<Sorted, c_int> {
    let mut asks: BTreeMap<u64, Ask> = BTreeMap::new();
    let mut uids = Vec::with_capacity(list.len());
    let mut at_once = 0;
    for p in list.iter_mut() {
        p.revents = 0;
        let mut uid = 0;
        if p.fd >= 0 {
            match crate::fd::lookup(p.fd) {
                None => p.revents = POLLNVAL,
                // (a regular file is always ready, as on Linux; a dead end is, as `/dev/null`)
                Some(Entry::File(_) | Entry::Dead(_)) => {
                    p.revents = sockshim::reported(POLLIN | POLLOUT, p.events);
                }
                // (a port cannot bind a port, OD277)
                Some(Entry::Epoll(_)) => return Err(EINVAL),
                Some(Entry::Stream(s)) => {
                    uid = s.uid();
                    asks.entry(uid)
                        .or_insert_with(|| Ask {
                            desc: Desc::Stream(Arc::downgrade(&s)),
                            held: Held::Stream(s),
                            events: 0,
                        })
                        .events |= p.events;
                }
                Some(Entry::Socket(s)) => {
                    uid = s.uid();
                    asks.entry(uid)
                        .or_insert_with(|| Ask {
                            desc: Desc::Socket(Arc::downgrade(&s)),
                            held: Held::Socket(s),
                            events: 0,
                        })
                        .events |= p.events;
                }
                Some(Entry::Unix(s)) => {
                    uid = s.uid();
                    asks.entry(uid)
                        .or_insert_with(|| Ask {
                            desc: Desc::Unix(Arc::downgrade(&s)),
                            held: Held::Unix(s),
                            events: 0,
                        })
                        .events |= p.events;
                }
                Some(Entry::Special(s)) => {
                    uid = s.uid();
                    asks.entry(uid)
                        .or_insert_with(|| Ask {
                            desc: Desc::Special(Arc::downgrade(&s)),
                            held: Held::Special(s),
                            events: 0,
                        })
                        .events |= p.events;
                }
            }
        }
        at_once += usize::from(p.revents != 0);
        uids.push(uid);
    }
    Ok(Sorted {
        asks,
        uids,
        at_once,
    })
}

/// Run `f`, which comes between a look for signals and a sleep and may call a server or close a descriptor (`sig::keeping_the_word`): what
/// it answers, and whether a handler ran in it (a lingering close hears signals).
fn between_looks<R>(f: impl FnOnce() -> R) -> (R, bool) {
    let before = crate::sig::handled();
    let r = crate::sig::keeping_the_word(|| {
        crate::testhooks::linger_now();
        f()
    });
    (r, crate::sig::handled() != before)
}

/// The answer of a wait in which a handler ran outside its own delivery: what was found, or `EINTR` unless the call never says it.
fn ended_by_handler(found: Vec<(u64, i16)>, never: bool) -> Result<Vec<(u64, i16)>, c_int> {
    if found.is_empty() && !never {
        return Err(EINTR);
    }
    Ok(found)
}

/// Make the set's registrations what `asks` says, touching only what differs.
fn ask(set: &Set, weak: &Weak<Set>, asks: &BTreeMap<u64, Ask>) -> Result<(), c_int> {
    let port = set.port();
    let mut st = set.state.lock();
    let gone: Vec<Id> = st
        .regs
        .keys()
        .copied()
        .filter(|id| !asks.contains_key(&id.0))
        .collect();
    for id in gone {
        st.remove(port, id);
    }
    let mut result = Ok(());
    for (&uid, a) in asks {
        let id = (uid, -1);
        let events = a.events as u16 as u32;
        match st.regs.get_mut(&id) {
            Some(r) if r.events == events => continue,
            Some(r) => r.events = events,
            None => {
                // (told first, looked at second: a change between is heard)
                a.held.watched_by(weak);
                st.regs.insert(
                    id,
                    Reg {
                        desc: a.desc.clone(),
                        events,
                        data: 0,
                        armed: true,
                        hung_up: false,
                        told: 0,
                        seen_in: None,
                        seen_out: None,
                        own_told: BTreeMap::new(),
                    },
                );
            }
        }
        if let Err(e) = st.refresh(port, id) {
            st.remove(port, id);
            result = Err(e);
            break;
        }
    }
    let garbage = core::mem::take(&mut st.garbage);
    drop(st);
    drop(garbage);
    result
}

fn poll_list(list: &mut [PollFd], timeout_ms: c_int) -> Result<c_int, c_int> {
    let deadline = deadline_of(timeout_ms);
    let Sorted { asks, at_once, .. } = sort_out(list)?;
    if asks.is_empty() {
        // nothing to watch: what is known, or a plain timed wait that a signal ends
        loop {
            // (what is ready is answered, handler or none: it runs as the call returns)
            if at_once > 0 {
                return Ok(at_once as c_int);
            }
            if crate::sig::deliver().ran {
                return Err(EINTR);
            }
            if deadline == 0 || (deadline != NEVER && now_ms() >= deadline) {
                return Ok(at_once as c_int);
            }
            match crate::sig::wait_any(&[], deadline, false) {
                crate::sig::Wait::Interrupted => return Err(EINTR),
                crate::sig::Wait::NoRoom => return Err(ENOMEM),
                crate::sig::Wait::Ready(_) | crate::sig::Wait::Timeout => {}
            }
        }
    }
    // (a last close may linger, and a signal that only this call's mask lets in is handled there)
    let heard = between_looks(|| drop(asks)).1;
    if heard && at_once == 0 && deadline != 0 {
        return Err(EINTR);
    }
    let set = mine()?;
    let weak = Arc::downgrade(&set);
    // (the descriptors are looked up again at each round: a handler, or another thread, may have changed them)
    let mut uids = Vec::new();
    let found = {
        let list = &mut *list;
        let uids = &mut uids;
        // SAFETY: the thread's set, alive (`mine`).
        unsafe {
            Set::wait(
                Arc::as_ptr(&set),
                if at_once > 0 { 0 } else { deadline },
                usize::MAX,
                at_once > 0,
                false,
                move |set| {
                    let sorted = sort_out(list)?;
                    *uids = sorted.uids;
                    ask(set, &weak, &sorted.asks)
                },
            )?
        }
    };
    let found: BTreeMap<u64, i16> = found.into_iter().collect();
    for (p, uid) in list.iter_mut().zip(uids) {
        if uid != 0 {
            p.revents = found
                .get(&uid)
                .map_or(0, |&now| sockshim::reported(now, p.events));
        }
    }
    let ready = list.iter().filter(|p| p.revents != 0).count();
    // (a handler that ran in the drop above, in a call that does not wait and found nothing)
    if heard && ready == 0 {
        return Err(EINTR);
    }
    Ok(ready as c_int)
}

/// `poll`: descriptors are registered in the calling thread's set, which keeps them from call to call, so that a call with nothing
/// changed costs a few system calls whatever their number.
#[no_mangle]
pub unsafe extern "C" fn poll(fds: *mut PollFd, nfds: u64, timeout_ms: c_int) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    if fds.is_null() && nfds > 0 {
        return fail(EFAULT);
    }
    if nfds > crate::fd::limits().0 {
        return fail(EINVAL);
    }
    // (no descriptors is a plain timed wait, and a null pointer is not a slice)
    let list: &mut [PollFd] = if nfds == 0 {
        &mut []
    } else {
        core::slice::from_raw_parts_mut(fds, nfds as usize)
    };
    poll_list(list, timeout_ms).unwrap_or_else(fail)
}

/// `<sys/select.h>`'s `FD_SETSIZE`: the descriptors an `fd_set` holds (OD393). `select` accepts a larger `n` up to the soft limit
/// (as Linux), reading `n.div_ceil(64)` words at each set pointer: a caller with descriptors past it passes a larger allocation.
const FD_SETSIZE: usize = 1024;

/// A set as `select` sees it: the words at the pointer, as many as `n` reaches.
#[repr(C)]
pub struct FdSet {
    pub(crate) bits: [u64; FD_SETSIZE / 64],
}

#[no_mangle]
pub unsafe extern "C" fn select(
    n: c_int,
    r: *mut FdSet,
    w: *mut FdSet,
    e: *mut FdSet,
    tv: *const [i64; 2],
) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    // (`n` over the soft limit, or over FD_SETSIZE if that is larger, is refused: Linux clamps instead, the OS tells; sets are read as
    // `n.div_ceil(64)` words)
    let n = match usize::try_from(n) {
        Ok(n) if n as u64 <= crate::fd::limits().0.max(FD_SETSIZE as u64) => n,
        _ => return fail(EINVAL),
    };
    let words = |s: *mut FdSet| s as *mut u64;
    let test = |s: *mut FdSet, i: usize| !s.is_null() && *words(s).add(i / 64) >> (i % 64) & 1 != 0;
    let mut fds = Vec::new();
    for i in 0..n {
        let mut ev = 0;
        if test(r, i) {
            ev |= POLLIN;
        }
        if test(w, i) {
            ev |= POLLOUT;
        }
        if ev != 0 || test(e, i) {
            fds.push(PollFd {
                fd: i as c_int,
                events: ev,
                revents: 0,
            });
        }
    }
    let timeout = if tv.is_null() {
        -1
    } else {
        (((*tv)[0] * 1000 + (*tv)[1] / 1000).clamp(0, i32::MAX as i64)) as c_int
    };
    if let Err(e) = poll_list(&mut fds, timeout) {
        return fail(e);
    }
    if fds.iter().any(|p| p.revents & POLLNVAL != 0) {
        return fail(EBADF);
    }
    for s in [r, w, e] {
        if !s.is_null() {
            // (the words `n` reaches: a caller's set may be no longer than that)
            core::slice::from_raw_parts_mut(words(s), n.div_ceil(64)).fill(0);
        }
    }
    let mut count = 0;
    for p in &fds {
        let i = p.fd as usize;
        if p.revents & (POLLIN | POLLHUP | POLLERR) != 0 && p.events & POLLIN != 0 {
            *words(r).add(i / 64) |= 1 << (i % 64);
            count += 1;
        }
        if p.revents & (POLLOUT | POLLERR) != 0 && p.events & POLLOUT != 0 {
            *words(w).add(i / 64) |= 1 << (i % 64);
            count += 1;
        }
    }
    count
}

// ---------------------------------------------------------------------------------------------------- epoll

const EPOLL_CLOEXEC: c_int = 0o2000000;
const EPOLL_CTL_ADD: c_int = 1;
const EPOLL_CTL_DEL: c_int = 2;
const EPOLL_CTL_MOD: c_int = 3;
const EPOLLEXCLUSIVE: u32 = 1 << 28;
const EPOLLWAKEUP: u32 = 1 << 29;
const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;
/// What may go with `EPOLLEXCLUSIVE` (Linux's list).
const EXCLUSIVE_OK: u32 =
    (POLLIN | POLLOUT | POLLERR | POLLHUP) as u32 | EPOLLWAKEUP | EPOLLET | EPOLLEXCLUSIVE;

/// `struct epoll_event` as riscv64 lays it out (not packed).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EpollEvent {
    pub(crate) events: u32,
    pub(crate) data: u64,
}

#[no_mangle]
pub extern "C" fn epoll_create1(flags: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if flags & !EPOLL_CLOEXEC != 0 {
        return fail(EINVAL);
    }
    match Set::new() {
        Ok(set) => crate::fd::install_cx(Entry::Epoll(set), flags & EPOLL_CLOEXEC != 0)
            .unwrap_or_else(fail),
        Err(e) => fail(e),
    }
}

#[no_mangle]
pub extern "C" fn epoll_create(size: c_int) -> c_int {
    let _entry = crate::sig::enter();
    if size <= 0 {
        return fail(EINVAL);
    }
    epoll_create1(0)
}

#[allow(clippy::map_entry)] // (the insert is one arm of several, after the look)
fn ctl(set: &Arc<Set>, op: c_int, fd: c_int, held: Held, ev: EpollEvent) -> Result<(), c_int> {
    let (uid, desc) = match &held {
        Held::Stream(s) => (s.uid(), Desc::Stream(Arc::downgrade(s))),
        Held::Socket(s) => (s.uid(), Desc::Socket(Arc::downgrade(s))),
        Held::Unix(s) => (s.uid(), Desc::Unix(Arc::downgrade(s))),
        Held::Special(s) => (s.uid(), Desc::Special(Arc::downgrade(s))),
    };
    let id = (uid, fd);
    let port = set.port();
    let mut st = set.state.lock();
    let r = match op {
        EPOLL_CTL_ADD => {
            st.prune(port);
            if st.regs.contains_key(&id) {
                Err(EEXIST)
            } else if ev.events & EPOLLEXCLUSIVE != 0 && ev.events & !EXCLUSIVE_OK != 0 {
                Err(EINVAL)
            } else {
                held.watched_by(&Arc::downgrade(set));
                st.regs.insert(
                    id,
                    Reg {
                        desc,
                        events: ev.events | (POLLERR | POLLHUP) as u32,
                        data: ev.data,
                        armed: true,
                        hung_up: false,
                        told: 0,
                        seen_in: None,
                        seen_out: None,
                        own_told: BTreeMap::new(),
                    },
                );
                st.arm(port, id, true).inspect_err(|_| {
                    st.remove(port, id);
                })
            }
        }
        EPOLL_CTL_MOD => match st.regs.get(&id) {
            None => Err(ENOENT),
            Some(r) if r.events & EPOLLEXCLUSIVE != 0 => Err(EINVAL),
            Some(r) => {
                // (an edge registration is bound afresh, so that what is true is told again, as Linux's modify does; and a binding's
                // trigger is fixed when it is made)
                if r.edge() || ev.events & EPOLLET != 0 {
                    st.unbind(port, id);
                }
                if let Some(r) = st.regs.get_mut(&id) {
                    r.events = ev.events | (POLLERR | POLLHUP) as u32;
                    r.data = ev.data;
                    r.armed = true;
                    r.hung_up = false;
                    r.told = 0;
                    r.seen_in = None;
                    r.seen_out = None;
                    r.own_told.clear();
                }
                st.arm(port, id, true)
            }
        },
        _ => {
            if st.remove(port, id) {
                Ok(())
            } else {
                Err(ENOENT)
            }
        }
    };
    // (what no binding will say must still wake a thread that already waits)
    let wake = r.is_ok() && (st.always.contains(&id) || st.due.contains(&id));
    let garbage = core::mem::take(&mut st.garbage);
    drop(st);
    drop(garbage);
    drop(held);
    if wake {
        set.ring();
    }
    r
}

/// A new epoll set, for a descriptor a started program is given (DSC2).
pub(crate) fn new_set() -> Result<Arc<Set>, c_int> {
    Set::new()
}

/// What `set` holds of `epoll_ctl`'s registrations: the descriptor, the number of the description it was added as (`Stream::uid` and its kin), the events
/// asked for and the data. (What `poll` is waiting on is not here: a `poll` is a call, not a registration.)
pub(crate) fn registrations(set: &Set) -> Vec<(c_int, u64, u32, u64)> {
    set.state
        .lock()
        .regs
        .iter()
        .filter(|((_, fd), _)| *fd >= 0)
        .map(|(&(uid, fd), r)| (fd, uid, r.events, r.data))
        .collect()
}

/// Put descriptor `fd`, whose description is `target`, in `set` as `epoll_ctl(EPOLL_CTL_ADD)` would (a started program's registrations are made again this way).
pub(crate) fn restore(
    set: &Arc<Set>,
    fd: c_int,
    target: Entry,
    events: u32,
    data: u64,
) -> Result<(), c_int> {
    let held = match target {
        Entry::File(_) | Entry::Dead(_) => return Err(EPERM),
        Entry::Epoll(_) => return Err(EINVAL),
        Entry::Stream(s) => Held::Stream(s),
        Entry::Socket(s) => Held::Socket(s),
        Entry::Unix(s) => Held::Unix(s),
        Entry::Special(s) => Held::Special(s),
    };
    ctl(set, EPOLL_CTL_ADD, fd, held, EpollEvent { events, data })
}

#[no_mangle]
pub unsafe extern "C" fn epoll_ctl(
    epfd: c_int,
    op: c_int,
    fd: c_int,
    event: *mut EpollEvent,
) -> c_int {
    let _entry = crate::sig::enter();
    let ev = if op == EPOLL_CTL_DEL {
        EpollEvent { events: 0, data: 0 }
    } else if event.is_null() {
        return fail(EFAULT);
    } else {
        *event
    };
    let (Some(ep), Some(target)) = (crate::fd::lookup(epfd), crate::fd::lookup(fd)) else {
        return fail(EBADF);
    };
    let held = match target {
        Entry::File(_) | Entry::Dead(_) => return fail(EPERM),
        // (a port cannot bind a port, OD277)
        Entry::Epoll(_) => return fail(EINVAL),
        Entry::Stream(s) => Held::Stream(s),
        Entry::Socket(s) => Held::Socket(s),
        Entry::Unix(s) => Held::Unix(s),
        Entry::Special(s) => Held::Special(s),
    };
    let Entry::Epoll(set) = ep else {
        return fail(EINVAL);
    };
    if !matches!(op, EPOLL_CTL_ADD | EPOLL_CTL_DEL | EPOLL_CTL_MOD)
        || (op == EPOLL_CTL_MOD && ev.events & EPOLLEXCLUSIVE != 0)
    {
        return fail(EINVAL);
    }
    match ctl(&set, op, fd, held, ev) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

#[no_mangle]
pub unsafe extern "C" fn epoll_wait(
    epfd: c_int,
    events: *mut EpollEvent,
    maxevents: c_int,
    timeout_ms: c_int,
) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    if maxevents <= 0 {
        return fail(EINVAL);
    }
    if events.is_null() {
        return fail(EFAULT);
    }
    let set = match crate::fd::lookup(epfd) {
        Some(Entry::Epoll(set)) => set,
        Some(_) => return fail(EINVAL),
        None => return fail(EBADF),
    };
    // (held for the call, as Linux holds the file: a `longjmp` out of a handler leaks this reference, and the set with it)
    // SAFETY: a counted reference, held for the call.
    let found = unsafe {
        Set::wait(
            Arc::as_ptr(&set),
            deadline_of(timeout_ms),
            maxevents as usize,
            false,
            true,
            |_| Ok(()),
        )
    };
    match found {
        Ok(found) => {
            // (what is told is consumed, an edge or a one-shot: a cancellation that a lingering close in the call heard waits for the next
            // point)
            if !found.is_empty() {
                crate::cancel::moved();
            }
            for (i, &(data, told)) in found.iter().enumerate() {
                events.add(i).write(EpollEvent {
                    events: u32::from(told as u16),
                    data,
                });
            }
            found.len() as c_int
        }
        Err(e) => fail(e),
    }
}

/// `epoll_wait` with the signal mask `sigmask` for the length of the call. (Signals are delivered at the calls that wait, so setting
/// the mask and waiting are one step.)
#[no_mangle]
pub unsafe extern "C" fn epoll_pwait(
    epfd: c_int,
    events: *mut EpollEvent,
    maxevents: c_int,
    timeout_ms: c_int,
    sigmask: *const u64,
) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    if sigmask.is_null() {
        return epoll_wait(epfd, events, maxevents, timeout_ms);
    }
    // (Linux's `epoll_pwait` that times out answers 0, whatever the mask let in: `Set::wait` has said `EINTR` where Linux does)
    with_mask(sigmask, false, || {
        epoll_wait(epfd, events, maxevents, timeout_ms)
    })
}

/// `wait` under the signal mask `*sigmask` (null: the mask as it is). With something ready the old mask is put back before any handler runs,
/// so a signal it blocks stays pending, as on Linux. With `late` (`ppoll`, `pselect`), a signal that found nothing ready and had no sleep
/// to interrupt (a time of zero, a deadline that passed) is delivered before the old mask is back, and is `EINTR`.
unsafe fn with_mask(sigmask: *const u64, late: bool, wait: impl FnOnce() -> c_int) -> c_int {
    if sigmask.is_null() {
        return wait();
    }
    // SAFETY: the caller's set.
    let held = match crate::sig::mask_for_wait(unsafe { *sigmask }) {
        Ok(h) => h,
        Err(e) => return fail(e),
    };
    let mut r = wait();
    if r == 0 && late && crate::sig::deliver().ran {
        r = fail(EINTR);
    }
    crate::sig::mask_after_wait(held);
    r
}

/// The timeout of `ppoll` in `poll`'s milliseconds, rounded up (null: none). `Err`: not a time.
unsafe fn ms_of(timeout: *const [i64; 2]) -> Result<c_int, c_int> {
    if timeout.is_null() {
        return Ok(-1);
    }
    // SAFETY: the caller's `timespec`.
    let [s, ns] = unsafe { *timeout };
    if s < 0 || !(0..1_000_000_000).contains(&ns) {
        return Err(EINVAL);
    }
    Ok(s.saturating_mul(1000)
        .saturating_add((ns + 999_999) / 1_000_000)
        .min(i64::from(i32::MAX)) as c_int)
}

/// `poll` with the signal mask `sigmask` for the length of the call: a signal it lets in between the change of the mask and the sleep is not
/// slept past (SGN4: the sender pokes the thread, and the sleep's stub looks).
#[no_mangle]
pub unsafe extern "C" fn ppoll(
    fds: *mut PollFd,
    nfds: u64,
    timeout: *const [i64; 2],
    sigmask: *const u64,
) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    // SAFETY: the caller's pointers.
    unsafe {
        let ms = match ms_of(timeout) {
            Ok(ms) => ms,
            Err(e) => return fail(e),
        };
        with_mask(sigmask, true, || poll(fds, nfds, ms))
    }
}

/// `select` with the signal mask `sigmask` for the length of the call, and a `timespec` it does not change.
#[no_mangle]
pub unsafe extern "C" fn pselect(
    n: c_int,
    r: *mut FdSet,
    w: *mut FdSet,
    e: *mut FdSet,
    timeout: *const [i64; 2],
    sigmask: *const u64,
) -> c_int {
    let _point = crate::cancel::point();
    let _entry = crate::sig::enter();
    // SAFETY: the caller's pointers.
    unsafe {
        let ms = match ms_of(timeout) {
            Ok(ms) => ms,
            Err(x) => return fail(x),
        };
        let tv = [i64::from(ms / 1000), i64::from(ms % 1000) * 1000];
        let tv = if ms < 0 { core::ptr::null() } else { &tv };
        with_mask(sigmask, true, || select(n, r, w, e, tv))
    }
}
