//! AF_UNIX sockets (SKT7, OD398, OD434; S9-SPEC 9.2 as amended on 2026-12-20). The decisions (addresses, message headers, the backlog, errno tables, poll masks) are in the host-tested
//! `unixshim` crate; this file applies them to channels and kernel sockets. **No server is in the data path** (a description two processes hold has a record in `unixd`, D31, which the calls that change its state ask and the data never does).
//!
//! * A **bound** socket is one channel: its read end is in the owner's description (`rd`), its write end in the file-tree node of its name (`fd::bind_node`, `MKSOCK`).
//!   `connect` asks the node's server once (`CONNSOCK`) for a duplicate of that write end and goes on alone.
//! * **Stream**: `connect` makes a kernel socket pair that carries rights (OD464: a stream's `SCM_RIGHTS` ride in the socket, there is no side channel) and writes one **hello** to the listener's channel, carrying the peer's half; `accept` is one
//!   `channel_read` of the listener's channel. The connected end is a [`fd::Stream`] (a kernel socket, as a `socketpair`'s end is), so reads, writes, `poll`, `shutdown` and the
//!   rest are the stream code's: [`fd::lookup`] gives it for the descriptor, and this file keeps only what a stream does not have (the names, `listen`).
//! * **Datagram** and **sequenced packet**: an end is a channel end; one message is one record (the sender's name, then the bytes). A `socketpair` is a channel pair; a bound datagram
//!   socket reads its own end and writes to the name's.
//! * **The backlog**: the listener sets its channel's capacity to the least capacity plus `backlog` hellos' cost; the kernel's WRITABLE on a connector's end is then up while fewer
//!   than `backlog + 1` hellos wait, so a connector waits for it (`unixshim::capacity_for`). Connectors that pass the check together may queue more: the backlog is exact to within the
//!   number of processes connecting at that moment.
//!
//! **A description that more than one process holds has a record (D31).** `fork`, a started program's bundle and `SCM_RIGHTS` give a description to another process, and what `bind`, `listen`,
//! `connect` or `shutdown` then do must be seen by every holder, as on Linux, where they share the one open file description. The state is kept in `unixd` (`/svc/unix`, `unixrec.rs`): a
//! description is **given a record when it is about to cross** ([`UnixObj::cross`]) unless it can never change (a listener), and the one handle `R` of the record goes with every holder. Each
//! holder keeps a copy of the state (`UnixObj::st`) at the record's version `rec_ver`; **a call that changes the state takes the record's claim** ([`UnixObj::begin`]), which brings the copy
//! up to date, does its work and commits the new state ([`UnixObj::finish`]); **a call that reads it** reads the record again ([`UnixObj::sync`]: a peek of the queue of `R`, which holds the state whole, with no call to the server) only while the copy can still change (a socket that
//! was only made or only bound, a datagram socket with no channel of its own to read), so a connected stream's data path, a bound datagram socket's `sendto` and `recv`, and an accepting
//! listener's calls never meet the server. A description that was never shared has no record, and no call asks anything of the server. **The record holds no handle** (OQ7): the state and the handles it made are one message in `R`'s queue, so a description sent into a queue only it reaches is held by queue entries alone and the collector frees it. `unixd` flips a change bit of `R` in each commit, which is what a poll or a receive that waits for a change binds ([`UnixObj::change_binding`]).
//!
//! **Locks.** `ctl` is held by `bind`, `listen` and `connect` over their requests (never over a wait for a connection); `st` (the state) is held only to read or replace it, never over a
//! call. The record's claim is taken inside `ctl` (and is held over the node's server's `MKSOCK` of a bind, which waits for no other holder), and no lock of this file is held over a
//! call that waits for another holder's claim but `ctl`. The claim's wait is the server's answer and nothing else: a signal does not end it (a claim is held over a few calls and no wait for a peer), and a holder that is stopped while it holds one
//! holds the others' `bind`, `listen` and `connect`. A claim is ended by its commit, by a release sent as it is dropped, and by the close of its channel when its holder dies (a
//! `fork` child closes the copies of its parent's other threads' claim channels, `unixrec::fork_child`). A call whose commit the service fails is not undone: the description is detached from
//! its record (this holder goes on as one with no record, the others see the last committed state), and a service that is gone when a call begins is the same. A description is held by every call
//! that uses it, so a handle it owns is closed only when its last holder lets go (`Drop`).

use crate::descflags::{Shared, NONBLOCK, SHUT_RD, SHUT_WR};
use crate::errno;
use crate::fd::{self, Entry};
use crate::peercred::Cred;
use crate::poll::{Look, Watchers};
use crate::sync::Mutex;
use crate::unixrec;
use crate::unixrights::Bundle;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::ffi::{c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use rt::abi::rights::Rights;
use rt::abi::signals as sig;
use rt::abi::status::Status;
use sockshim::errno::*;
use sockshim::Local;
use unixshim::errno::EPROTOTYPE;
use unixshim::{bits, Addr, HelloKind, MsgKind, Ty};

const SO_PASSCRED: c_int = 16;
const SO_PEERCRED: c_int = 17;
use waitcore::bindset::Watch;

const NEVER: u64 = u64::MAX;
const EIO: c_int = 5;

fn fail(e: c_int) -> c_int {
    errno::set(e);
    -1
}

fn failn(e: c_int) -> isize {
    errno::set(e);
    -1
}

fn now() -> u64 {
    rt::sys::clock_get()
}

fn deadline_of(ms: u64) -> u64 {
    if ms == 0 {
        NEVER
    } else {
        now().saturating_add(ms)
    }
}

/// What a node's server keeps of a socket's channel: the rights `CONNSOCK` promises (WRITE, WAIT, INSPECT, SIGNAL_PEER, TRANSFER, DUPLICATE), never READ: a connector cannot take
/// another's messages.
const NODE_RIGHTS: u32 = Rights::WRITE.0
    | Rights::WAIT.0
    | Rights::INSPECT.0
    | Rights::SIGNAL_PEER.0
    | Rights::TRANSFER.0
    | Rights::DUPLICATE.0;

/// `SOL_SOCKET` options that are not in `sockshim::opt`.
const SO_ACCEPTCONN: c_int = 30;
const SO_PROTOCOL: c_int = 38;
const SO_DOMAIN: c_int = 39;
/// Linux's default for `SO_RCVBUF` and `SO_SNDBUF` of an AF_UNIX socket (`net.core.rmem_default`).
const BUF_DEFAULT: i32 = 212_992;

// ---------------------------------------------------------------------------------------------------------- the object

/// A connected stream: its kernel socket (a [`fd::Stream`], which owns the handle), and the two names.
#[derive(Clone)]
struct StreamEnd {
    s: Arc<fd::Stream>,
    local: Addr,
    peer: Addr,
}

/// A message socket's end: the channel it reads (`rx`, 0 for none) and the one it writes (`tx`, 0 for none; the same handle as `rx` for a pair). `pair` says that the channel's other end
/// is another socket's whole end (a `socketpair`, a connected sequenced-packet socket), whose user bits carry the half-closes.
#[derive(Clone)]
struct MsgEnd {
    rx: u64,
    tx: u64,
    pair: bool,
    local: Addr,
    peer: Option<Addr>,
}

#[derive(Clone)]
enum State {
    Fresh,
    Bound { addr: Addr, rd: u64 },
    Listening { addr: Addr, rd: u64 },
    Stream(StreamEnd),
    Msg(MsgEnd),
}

struct Inner {
    state: State,
    /// Every handle this description owns that a [`fd::Stream`] does not: closed when it goes.
    owned: Vec<u64>,
    /// Sends under way on the connected peer's write end (a datagram socket's `tx`), and the ends a reconnect replaced while some were: closed by the last of them.
    users: usize,
    retired: Vec<u64>,
}

/// A socket's description: what the descriptors that share it point to.
pub struct UnixObj {
    ty: Ty,
    uid: u64,
    /// `O_NONBLOCK` and `SHUT_RD` of a socket that is not a connected stream (a connected stream's are its [`fd::Stream`]'s).
    flags: Shared,
    rcv_ms: AtomicU64,
    snd_ms: AtomicU64,
    rcvbuf: AtomicU32,
    /// `SO_RCVLOWAT` as set (0: never set), kept so that a value set before `connect` reaches the stream end made by it, and an accepted socket inherits the listener's (T410).
    lowat: AtomicU32,
    sndbuf: AtomicU32,
    reuse: AtomicBool,
    watchers: Mutex<Watchers>,
    ctl: Mutex<()>,
    st: Mutex<Inner>,
    /// The scratch socket pair of a datagram's copies ([`Scratch`]).
    scratch: Mutex<Option<Scratch>>,
    /// The record of the description (D31): `R`, the one handle every holder of it holds (0: none, the description is held by one process or is a listener), and the version of the
    /// state this copy has.
    rec: AtomicU64,
    /// The record handles after a detach, every one of them: not closed until the description goes (a thread that loaded a number may be using it). A description that is
    /// given a record again after a detach (a fork) and detached again keeps both. **Bounded**: one per record the description was given, which is one per successful `Make` of this
    /// process (its job's IPC quota and its handle table), and a record is given only when the description crosses with none.
    rec_old: Mutex<Vec<u64>>,
    rec_ver: AtomicU64,
    /// The serial, in the queue of `R`, of the newest message this copy has looked at: the next look begins above it (one syscall when nothing was parked since).
    rec_serial: AtomicU64,
    /// While this socket listens: the end whose closing tells the process server that it no longer does (0: none).
    listening: AtomicU64,
    /// Who is at the other end (`SO_PEERCRED`), and whether `SO_PASSCRED` was set.
    cred: Mutex<Cred>,
    passcred: AtomicBool,
}

impl UnixObj {
    /// The registration to carry over an `exec` (0: this socket does not listen).
    pub(crate) fn life(&self) -> u64 {
        self.listening.load(Ordering::SeqCst)
    }

    /// Take the registration an `exec` carried here: kept as long as this socket is, and replaced by a `listen` of its own.
    pub(crate) fn adopt_life(&self, h: u64) {
        let old = self.listening.swap(h, Ordering::SeqCst);
        if old != 0 {
            rt::sys::handle_close(old);
        }
    }

    fn new(ty: Ty, nonblock: bool, state: State, owned: Vec<u64>) -> Arc<UnixObj> {
        Arc::new(UnixObj {
            ty,
            uid: crate::poll::next_uid(),
            flags: Shared::new(if nonblock { NONBLOCK } else { 0 }),
            rcv_ms: AtomicU64::new(0),
            snd_ms: AtomicU64::new(0),
            rcvbuf: AtomicU32::new(0),
            lowat: AtomicU32::new(0),
            sndbuf: AtomicU32::new(0),
            reuse: AtomicBool::new(false),
            watchers: Mutex::new(Watchers::new()),
            ctl: Mutex::new(()),
            scratch: Mutex::new(None),
            rec: AtomicU64::new(0),
            rec_old: Mutex::new(Vec::new()),
            rec_ver: AtomicU64::new(0),
            rec_serial: AtomicU64::new(0),
            listening: AtomicU64::new(0),
            cred: Mutex::new(Cred::Unknown),
            passcred: AtomicBool::new(false),
            st: Mutex::new(Inner {
                state,
                owned,
                users: 0,
                retired: Vec::new(),
            }),
        })
    }

    pub fn uid(&self) -> u64 {
        self.uid
    }

    pub fn ty(&self) -> Ty {
        self.ty
    }

    /// The state, as it is now: a copy that can still change is brought up to date from the record first (D31).
    fn state(&self) -> State {
        self.sync();
        self.st.lock().state.clone()
    }

    /// The state this copy has, with no look at the record (inside a claim, which has just made it current).
    fn state_here(&self) -> State {
        self.st.lock().state.clone()
    }

    /// The description as the stream code sees it, when it is a connected stream.
    pub(crate) fn io_entry(&self) -> Option<Entry> {
        self.sync();
        match &self.st.lock().state {
            State::Stream(e) => Some(Entry::Stream(e.s.clone())),
            _ => None,
        }
    }

    /// Whether this is a stream socket whose connection is made (its calls are the stream code's).
    pub(crate) fn is_connected_stream(&self) -> bool {
        self.sync();
        matches!(self.st.lock().state, State::Stream(_))
    }

    pub(crate) fn nonblocking(&self) -> bool {
        self.flags.get(NONBLOCK)
    }

    pub fn watch(&self, set: &Weak<crate::poll::Set>) {
        self.watchers.lock().add(set);
        // (a connected stream's own `shutdown` rings its stream's watchers)
        if let State::Stream(e) = &self.st.lock().state {
            e.s.watch(set);
        }
    }

    /// Tell the sets that watch the socket to look again (its state or its half-closes changed).
    fn changed(&self) {
        let sets = self.watchers.lock().list();
        crate::poll::tell(sets, self.uid, true);
    }

    /// Make the flags the description event's (a wait is about to be told of a `shutdown` by another thread or process).
    pub fn share(&self) -> Result<(), c_int> {
        if let State::Stream(e) = &self.st.lock().state {
            return e.s.share();
        }
        self.flags.share(|| self.changed())
    }

    /// The description is about to cross to another process (a `fork`, a started program's bundle, `SCM_RIGHTS`): its flags are the description event's, and its state is given
    /// a record in `unixd` if it can still change (D31). A program with no record service (no `/svc/unix` in its view) shares the flags alone.
    pub fn cross(&self) -> Result<(), c_int> {
        self.share()?;
        let had = self.rec.load(Ordering::SeqCst) != 0;
        self.give_record()?;
        if !had && self.rec.load(Ordering::SeqCst) != 0 {
            // (a poll or a receive that is waiting for a change began before the record was made, so it is bound to nothing of it: it is told to look again, and binds `R`. The
            // waiters hear it by the event's "moved" bit, which they arm an edge binding on before they look: asserted, never a level. The "bound" bit is a bind's alone)
            self.flags.ring_moved();
            self.changed();
        }
        Ok(())
    }

    /// The event of the flags and what a bundle record needs (`bundle.rs`).
    pub(crate) fn flag_event(&self) -> Option<u64> {
        match &self.st.lock().state {
            State::Stream(e) => e.s.flags.event(),
            _ => self.flags.event(),
        }
    }

    /// `(nonblock, shut_rd, shut_wr)` as they are now (a connected stream's shut halves are the kernel socket's, SC3: not flags).
    pub(crate) fn flag_bits(&self) -> (bool, bool, bool) {
        match &self.st.lock().state {
            State::Stream(e) => {
                let f = e.s.flags.flags();
                (f & NONBLOCK != 0, false, false)
            }
            _ => {
                let f = self.flags.flags();
                (f & NONBLOCK != 0, f & SHUT_RD != 0, f & SHUT_WR != 0)
            }
        }
    }
}

impl Drop for UnixObj {
    fn drop(&mut self) {
        // (no call can be under way: each holds a reference)
        let g = self.st.get_mut();
        for &h in g.owned.iter().chain(g.retired.iter()) {
            rt::sys::handle_close(h);
        }
        Scratch::discard(self.scratch.get_mut());
        let life = *self.listening.get_mut();
        if life != 0 {
            rt::sys::handle_close(life);
        }
        // (this holder's handle of the record: the record goes with the last)
        let r = *self.rec.get_mut();
        for &r in self.rec_old.get_mut().iter().chain(core::iter::once(&r)) {
            if r != 0 {
                rt::sys::handle_close(r);
            }
        }
    }
}

impl Inner {
    /// A connected datagram socket's write end is replaced or dropped: closed now, or by the last send that uses it.
    fn retire(&mut self, h: u64) {
        if h == 0 {
            return;
        }
        if let Some(i) = self.owned.iter().position(|&x| x == h) {
            self.owned.swap_remove(i);
        }
        if self.users == 0 {
            rt::sys::handle_close(h);
        } else {
            self.retired.push(h);
        }
    }

    /// A send that used the write end is over.
    fn release(&mut self) {
        self.users = self.users.saturating_sub(1);
        if self.users == 0 {
            for h in self.retired.drain(..) {
                rt::sys::handle_close(h);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------- the record (D31)

fn koid_of(h: u64) -> u64 {
    rt::sys::handle_basic(h).map_or(0, |b| b.koid)
}

impl State {
    /// Whether another holder's `bind`, `listen` or `connect` can still change what this copy is, so that it asks the record before it is believed: a socket that was only made or only
    /// bound, and a datagram socket with no channel of its own to read (waiting for a name). A listener, a connected stream, a message socket's end and a bound datagram socket do not.
    fn is_provisional(&self, ty: Ty) -> bool {
        match self {
            State::Fresh | State::Bound { .. } => true,
            State::Msg(m) => ty == Ty::Dgram && m.rx == 0,
            _ => false,
        }
    }
}

impl UnixObj {
    /// Bring a copy that can still change up to date from the record (nothing is asked of a description without one, or of a copy that cannot change).
    fn sync(&self) {
        if self.rec.load(Ordering::SeqCst) != 0 && self.st.lock().state.is_provisional(self.ty) {
            let _ = self.refresh();
        }
    }

    /// Ask the record whatever the copy is (`getsockname`, `getpeername`, a datagram `send` that uses the peer another holder may have changed).
    fn sync_all(&self) {
        if self.rec.load(Ordering::SeqCst) != 0 {
            let _ = self.refresh();
        }
    }

    /// **The arming protocol: what every kind of waiter reads, binds and looks at, in which order, and why no count of flips, commits, crosses or detaches loses a wake** (OQ7;
    /// modelled, order by order and with a second waiter, in `proto/tests/unixrec_order.rs`, which has a control for each mistake).
    ///
    /// **Rule 0: no waiter ever lowers anything, and nothing is read as a level that a waiter, a commit or a ring can flip back.** A wait that lowers a shared bit erases what another waiter
    /// (in this process or another) has armed on (the fourth lost wake of the review); a level read after a look misses an even number of flips (the first three). What a waiter relies on
    /// instead is the kernel's EDGE semantics (SYSCALLS, port_bind): *a write of 1 to a bit is an assertion whether or not the bit was up*, *every assertion after the bind is a packet that
    /// stays until a wait takes it*, and *a bind reports once the bits of its mask that are up when it is made*. So every wait is: **bind first, read second, look third**; whatever
    /// happened before the bind is either reported once at the bind (a spurious pass) or is in what the reads and the look then see, and whatever happened after the bind is a packet.
    ///
    /// What can change under a waiter: (1) the record's state: a commit by any holder, which `unixd` announces by raising one of `R`'s two change bits (commit k raises A when k is odd and
    /// B when k is even, and lowers the other: each commit *asserts* one bit); (2) the record coming (`cross`: stores `rec`, then asserts the description event's MOVED bit) or going
    /// (`detach`: clears `rec`, then asserts MOVED), any number of times, by any thread; (3) a bind of a description with no record (the event's BOUND bit) and `shutdown(SHUT_RD)` (SHUT_RD):
    /// levels of the event that are only ever raised and stay (a wait that finds one up looks at a state that has it).
    ///
    /// | waiter | order | binds | why nothing is lost |
    /// |---|---|---|---|
    /// | `recvv`'s wait for a name | (a pass) **bind** on the thread's sleep port (`poll::NameWait`, slots; a port of its own, not the `poll` set's): MOVED EDGE (slot 2, kept for the call), the SHUT_RD/BOUND levels (slot 0) and R's change bits **A, B and PEER_CLOSED**, EDGE (slot 1, `change_watch`, which **reads** `rec`); then **look** (`state_strict`: a look that fails fails the call); then sleep | slots keep what they have within one wait, so a bit up at a bind is reported once, not at each pass; a nested wait in a handler resets the slots, so **every pass binds again** (a bit up at the fresh bind is reported once: a spurious pass at worst); a change of `rec` is rebound (unbind, bind) before the look | a cross or detach before the MOVED bind is reported at it (the bit is up); after it, a packet; either way the look comes after the bind and sees it. A commit after R's bind is a packet (every commit raises one of A, B); one before it is in the look, and a bit up at the bind is reported once. The server's end of `R` closed (a commit parked and never flipped: the committer's `unixd` died between the write and the flip) is PEER_CLOSED on `R`, up at the bind or asserted after it. |
    /// | `poll`/epoll set (level, EDGE, ONESHOT; also rebuilt after a fork) | `look`: read `rec` (`change_watch`), look at the state (`state_strict`; this refreshes the copy); then the set **binds** (`poll::State::refresh`) and keeps the binding | the watch says `edge: true` (never inferred from the bits), so R's bits are EDGE whatever the registration is | the look comes before the bind here, which is why both bits are bound (and PEER_CLOSED): every commit raises one, so every commit after the bind is a packet and any before it is reported once at the bind. A cross or detach is `changed()`: it marks every set that watches the description (`watched_by`, before its look), which looks again and takes the new `R`. |
    ///
    /// **PEER_CLOSED cannot make a set or a wait spin**: it is up for good once the server's end is gone, and an EDGE binding reports a bit that is up once, at the bind, then only an assertion
    /// (a close asserts it once; a peek does not hold a message out, so does not assert it again). Slots and set bindings are kept, so a bind is made again only for a different `R`.
    ///
    /// Costs, all spurious and harmless: one extra pass of a wait for a name after the first cross or detach (MOVED is up at its bind); an extra look of a set per bind of its change watch; an
    /// `EPOLLET` registration of a Fresh or Bound socket (which can only be told `POLLOUT`) is told it once more per commit of the record.
    ///
    /// The copy's cursor (`rec_serial`) is not part of any wait: it is only the start of the next peek, and moves with the install (or when the message is looked at and is unusable).
    ///
    /// What tells of a commit to the record by any holder, or of its server's end going: the record's channel `R` and **both change bits and PEER_CLOSED**, bound EDGE by a set and by a
    /// wait for a name (see the protocol above; `unixd` raises one of the two bits in each commit, and a server that dies after it parked a commit and before it flipped leaves only
    /// PEER_CLOSED to say so). `None` for a description with no record. Read **before** the state is looked at.
    fn change_watch(&self) -> Option<(u64, u32)> {
        let r = self.rec.load(Ordering::SeqCst);
        (r != 0).then_some((
            r,
            proto::unixrec::CHANGED_A | proto::unixrec::CHANGED_B | rt::abi::signals::PEER_CLOSED,
        ))
    }

    /// Bring the copy up to date from `R`'s queue. `Err` when the look **failed** (the handle table is full, no memory, a queue that cannot be used): the cursor has not moved, and a
    /// waiter must not take it for "nothing new" (the packet that woke it is taken: it would sleep forever); a caller that does not wait may ignore it. A record whose server is gone
    /// (`Unavailable`) has nothing newer: `Ok`.
    fn refresh(&self) -> Result<(), c_int> {
        let r = self.rec.load(Ordering::SeqCst);
        if r == 0 {
            return Ok(());
        }
        if FAIL_LOOKS.load(Ordering::SeqCst) {
            return Err(ENOMEM);
        }
        // (the state is read from the queue of `R`, with no call to the service; a service that is gone leaves the copy as it is: nothing is invented)
        // (from the serial of the newest message this copy has seen: nothing parked since is `None`, and costs one call that makes no handle)
        // (**the cursor moves after the state is installed, never before**: a thread that finds the cursor past a message must find its state in the copy, or it would sleep on a change it
        // has not looked at. `install` and `adopt_names` store it with `rec_ver`, under the copy's lock, **and only while `rec` is still `r`**: a message of a record the description has
        // left since is not this copy's)
        match unixrec::fetch_after(r, self.rec_serial.load(Ordering::SeqCst)) {
            Ok(Some(f)) => {
                if f.ver > self.rec_ver.load(Ordering::SeqCst) {
                    self.install(r, f);
                } else {
                    // (`rec_ver` is stored after an install is done: a copy at this version has it)
                    {
                        let _g = self.st.lock();
                        if self.rec.load(Ordering::SeqCst) == r {
                            self.rec_serial.fetch_max(f.serial, Ordering::SeqCst);
                        }
                    }
                    for &h in &f.handles {
                        rt::sys::handle_close(h);
                    }
                }
                Ok(())
            }
            Ok(None) | Err(unixrec::Error::Unavailable) => Ok(()),
            Err(unixrec::Error::Errno(e)) => Err(e),
        }
    }

    /// [`UnixObj::state`] for a caller that waits on what it sees: a look that failed is its error.
    fn state_strict(&self) -> Result<State, c_int> {
        if self.rec.load(Ordering::SeqCst) != 0 && self.st.lock().state.is_provisional(self.ty) {
            self.refresh()?;
        }
        Ok(self.st.lock().state.clone())
    }

    /// The end of a connection made of the kernel socket `h`: the description's own flags go on being the description event's (the stream takes a duplicate of it,
    /// so that `O_NONBLOCK` and `SHUT_RD` stay shared by every holder across the connect).
    fn stream_end(&self, h: u64, local: Addr, peer: Addr) -> StreamEnd {
        let s = fd::pair_stream(h, self.flags.get(NONBLOCK), self.uid);
        if let Some(ev) = self.flags.event() {
            let d = rt::sys::handle_duplicate(ev, Rights::SAME.0);
            if d.status == 0 && !s.flags.take_event(d.a1 as u64, &[h]) {
                rt::sys::handle_close(d.a1 as u64);
            }
        }
        s.flags.set_timeouts(
            self.rcv_ms.load(Ordering::Relaxed),
            self.snd_ms.load(Ordering::Relaxed),
        );
        // (T410: a mark set before `connect` is the new end's)
        if let Some(v) = Some(self.lowat.load(Ordering::Relaxed)).filter(|v| *v > 1) {
            let _ = crate::lowat::set(s.h, v as i32);
        }
        StreamEnd { s, local, peer }
    }

    /// Make this copy what the record says (a version newer than the copy's). The handles that came are duplicates for this process: one that is the same object as a handle the copy has
    /// already is closed and the copy's own kept, so a call that is under way on it never meets a handle that went.
    fn install(&self, r: u64, f: unixrec::Fetched) {
        let close_all = |hs: &[u64]| {
            for &h in hs {
                rt::sys::handle_close(h);
            }
        };
        // (**a message that cannot be installed has been looked at**: the cursor moves past it under the copy's lock, as for one that is, so that the next peek begins above it. The copy
        // has no state to be stale on: nothing of the message is in it, and a reader that finds the cursor past it finds the state as the older messages left it)
        let unusable = |r: u64, hs: &[u64]| {
            let _g = self.st.lock();
            if self.rec.load(Ordering::SeqCst) == r {
                self.rec_serial.fetch_max(f.serial, Ordering::SeqCst);
            }
            close_all(hs);
        };
        let Some(rs) = unixshim::record::decode(&f.body) else {
            return unusable(r, &f.handles);
        };
        if rs.by_holders {
            // (a record made when the description crossed: every holder has its handles. What the record says is the names)
            return self.adopt_names(r, rs, f);
        }
        if fdbundle::unix_role_handles(rs.role) != Some(f.handles.len()) {
            return unusable(r, &f.handles);
        }
        let mut g = self.st.lock();
        // (**the message is `r`'s: if the description has left `r` since the fetch (a detach, a cross again), it is dropped: the version and the cursor are the new record's own)
        if self.rec.load(Ordering::SeqCst) != r {
            drop(g);
            return close_all(&f.handles);
        }
        if f.ver <= self.rec_ver.load(Ordering::SeqCst) {
            self.rec_serial.fetch_max(f.serial, Ordering::SeqCst);
            drop(g);
            return close_all(&f.handles);
        }
        // (the objects this copy holds, by their kernel id)
        let mut known: Vec<(u64, u64)> = Vec::new();
        for &h in &g.owned {
            known.push((koid_of(h), h));
        }
        if let State::Stream(e) = &g.state {
            known.push((koid_of(e.s.h), e.s.h));
        }
        let mut hs: Vec<u64> = Vec::new();
        let mut fresh: Vec<u64> = Vec::new();
        for &h in &f.handles {
            let k = koid_of(h);
            match known.iter().find(|(kk, _)| *kk == k && k != 0) {
                Some(&(_, mine)) => {
                    rt::sys::handle_close(h);
                    hs.push(mine);
                }
                None => {
                    hs.push(h);
                    fresh.push(h);
                }
            }
        }
        let peer = rs.peer.clone();
        if rs.role == role::STREAM {
            let same = matches!(&g.state, State::Stream(e) if e.s.h == hs[0]);
            if same {
                if let State::Stream(e) = &mut g.state {
                    e.local = rs.local;
                    e.peer = peer.unwrap_or(Addr::Unnamed);
                }
            } else {
                // (the halves are the stream's now: not in `owned`)
                let end = self.stream_end(hs[0], rs.local, peer.unwrap_or(Addr::Unnamed));
                g.state = State::Stream(end);
            }
        } else {
            let Some(new) = state_of(self.ty, rs.role, rs.local, peer, &hs) else {
                // (`rec` is `r`: checked above, under the same lock)
                self.rec_serial.fetch_max(f.serial, Ordering::SeqCst);
                drop(g);
                return close_all(&fresh);
            };
            // (a datagram socket's write end that another holder replaced is let go once the sends that use it are over)
            let old_tx = match &g.state {
                State::Msg(m) if !m.pair => m.tx,
                _ => 0,
            };
            if let State::Msg(m) = &new {
                if old_tx != 0 && (m.tx != old_tx || m.pair) {
                    g.retire(old_tx);
                }
            }
            g.owned.extend(fresh);
            g.state = new;
        }
        self.rec_ver.store(f.ver, Ordering::SeqCst);
        self.rec_serial.fetch_max(f.serial, Ordering::SeqCst);
        drop(g);
        self.changed();
    }

    /// A record made as the description crossed (no handles of its own) says what the names are now: the copy keeps its handles and takes the names.
    fn adopt_names(&self, r: u64, rs: unixshim::record::RecState, f: unixrec::Fetched) {
        for &h in &f.handles {
            rt::sys::handle_close(h);
        }
        let mut g = self.st.lock();
        // (the record `rs` came from: the description may have left it since the fetch)
        if self.rec.load(Ordering::SeqCst) != r {
            return;
        }
        if f.ver <= self.rec_ver.load(Ordering::SeqCst) {
            self.rec_serial.fetch_max(f.serial, Ordering::SeqCst);
            return;
        }
        match &mut g.state {
            State::Bound { addr, .. } | State::Listening { addr, .. } => *addr = rs.local,
            State::Stream(e) => {
                e.local = rs.local;
                e.peer = rs.peer.unwrap_or(Addr::Unnamed);
            }
            State::Msg(m) => m.local = rs.local,
            State::Fresh => {}
        }
        self.rec_ver.store(f.ver, Ordering::SeqCst);
        self.rec_serial.fetch_max(f.serial, Ordering::SeqCst);
        drop(g);
        self.changed();
    }

    /// Give the description a record, if it can still change and has none (the caller is about to hand it to another process): the state and duplicates of its handles go to the
    /// service, and the one handle of the record is this description's from then on. A program with no record service shares the flags alone.
    fn give_record(&self) -> Result<(), c_int> {
        if self.rec.load(Ordering::SeqCst) != 0 {
            return Ok(());
        }
        let _ctl = self.ctl.lock();
        if self.rec.load(Ordering::SeqCst) != 0
            || matches!(self.state_here(), State::Listening { .. })
        {
            return Ok(());
        }
        let r = self
            .record_of_local(true)
            .and_then(|(body, hs)| match unixrec::make(&body, &hs) {
                Ok(r) => Ok(r),
                Err(unixrec::Error::Unavailable) => Err(UNAVAILABLE),
                Err(e) => Err(e.errno()),
            });
        match r {
            Ok(r) => {
                // (the three stores are one step to an install, which looks at `rec` under this lock: a message fetched from the record the description had before is dropped, and one from
                // this record sees its version and cursor whole)
                let _g = self.st.lock();
                self.rec.store(r, Ordering::SeqCst);
                self.rec_ver.store(1, Ordering::SeqCst);
                self.rec_serial.store(0, Ordering::SeqCst);
                Ok(())
            }
            Err(e) if e == UNAVAILABLE => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The record's body for this copy's state, and duplicates of the handles it names (the caller gives them to the service).
    /// `by_holders`: the record is made as the description crosses, and holds none of its handles (every holder has them: a record that held a socket's own ends would keep it alive
    /// beyond every program that uses it, and a socket queued in itself would never be collected, IF1).
    fn record_of_local(&self, by_holders: bool) -> Result<(Vec<u8>, Vec<u64>), c_int> {
        let d = self.describe_local();
        let n = if by_holders {
            0
        } else {
            fdbundle::unix_role_handles(d.role).unwrap_or(0)
        };
        let mut hs: Vec<u64> = Vec::new();
        for &h in &d.handles[..n] {
            let c = rt::sys::handle_duplicate(h, Rights::SAME.0);
            if c.status != 0 {
                for &x in &hs {
                    rt::sys::handle_close(x);
                }
                return Err(EMFILE);
            }
            hs.push(c.a1 as u64);
        }
        let body = unixshim::record::encode(&unixshim::record::RecState {
            role: d.role,
            local: d.local,
            peer: d.peer,
            by_holders,
        });
        match body {
            Some(b) => Ok((b, hs)),
            None => {
                for &x in &hs {
                    rt::sys::handle_close(x);
                }
                Err(ENOMEM)
            }
        }
    }

    /// Take the record's claim, if the description has a record, with the state it holds installed here: no other holder changes the state until the claim is committed or dropped
    /// (a holder that asks meanwhile waits in the server, in order). The caller holds `ctl`.
    fn begin(&self) -> Result<Option<Begun>, c_int> {
        let r = self.rec.load(Ordering::SeqCst);
        if r == 0 {
            return Ok(None);
        }
        // (the claim brings the state it was granted at: the body is read whatever this copy has)
        let mut c = match unixrec::claim(r) {
            Ok(c) => c,
            // (the service is gone: the description goes on as one with no record, shared by its flags alone; nothing was changed yet)
            Err(unixrec::Error::Unavailable) => {
                self.detach();
                return Ok(None);
            }
            Err(e) => return Err(e.errno()),
        };
        let f = core::mem::replace(
            &mut c.fetched,
            unixrec::Fetched {
                ver: 0,
                serial: 0,
                body: Vec::new(),
                handles: Vec::new(),
            },
        );
        let base = unixshim::record::decode(&f.body);
        if f.ver > self.rec_ver.load(Ordering::SeqCst) {
            self.install(r, f);
        } else {
            for &h in &f.handles {
                rt::sys::handle_close(h);
            }
        }
        Ok(Some(Begun {
            claim: c,
            base,
            before: self.shape(),
        }))
    }

    /// The description is no longer given a record by this holder: the call that failed to say what it did to it (the service is gone or refused) is not undone, and the other
    /// holders see the state as of the last commit, as they would of a description with no record.
    fn detach(&self) {
        // (under the copy's lock, which an install looks at `rec` under)
        let r = {
            let _g = self.st.lock();
            self.rec.swap(0, Ordering::SeqCst)
        };
        if r != 0 {
            // (kept open, not used again by a call that begins: a thread that has the number is using the handle still)
            self.rec_old.lock().push(r);
            // (a receive that waits for a name was bound to `R`'s change bit, which no commit will raise now: it is told to look again, and binds the event's bits alone)
            self.flags.ring_moved();
            self.changed();
        }
    }

    /// The role of the copy's state and the kernel ids of its handles: two shapes that are equal are the same objects.
    fn shape(&self) -> (u8, Vec<u64>) {
        let d = self.describe_local();
        let n = fdbundle::unix_role_handles(d.role).unwrap_or(0);
        (d.role, d.handles[..n].iter().map(|&h| koid_of(h)).collect())
    }

    /// Commit this copy's state, which the caller changed under the claim `begin` took, and end the claim. A change of the names alone on a record made as the description crossed
    /// (the handles are the same objects, and the record holds none of them: every holder has them) sends no handle, so that record goes on holding none; any other commit sends
    /// duplicates of the copy's handles, which the service parks in the queue of `R` together with the version and the body. A service that fails the commit leaves the call done (its
    /// work is not undone): the description is detached from the record, as one the service never knew. **Nothing after the commit is part of it**: the service raises the change bit of
    /// `R` itself, so a holder killed from here on leaves no poller asleep.
    fn finish(&self, begun: Option<Begun>) -> Result<(), c_int> {
        let Some(b) = begun else {
            return Ok(());
        };
        let d = self.describe_local();
        let by_holders = match &b.base {
            Some(base) if base.by_holders => {
                let n = fdbundle::unix_role_handles(d.role).unwrap_or(0);
                let now: Vec<u64> = d.handles[..n].iter().map(|&h| koid_of(h)).collect();
                (d.role, now) == b.before
            }
            _ => false,
        };
        let sent = if by_holders {
            let body = unixshim::record::encode(&unixshim::record::RecState {
                role: d.role,
                local: d.local,
                peer: d.peer,
                by_holders: true,
            });
            match body {
                Some(body) => b.claim.commit(&body, &[]),
                None => Err(unixrec::Error::Errno(ENOMEM)),
            }
        } else {
            match self.record_of_local(false) {
                Ok((body, hs)) => b.claim.commit(&body, &hs),
                Err(e) => Err(unixrec::Error::Errno(e)),
            }
        };
        match sent {
            Ok(v) => {
                self.rec_ver.fetch_max(v, Ordering::SeqCst);
            }
            Err(_) => self.detach(),
        }
        Ok(())
    }
}

/// The record's claim, and the body it found.
struct Begun {
    claim: unixrec::Claim,
    base: Option<unixshim::record::RecState>,
    /// The copy's shape when the claim was taken and the record installed (see `UnixObj::shape`).
    before: (u8, Vec<u64>),
}

/// The state of a record whose role is not a stream's: `hs` are the handles of the role, in its order.
fn state_of(ty: Ty, role: u8, local: Addr, peer: Option<Addr>, hs: &[u64]) -> Option<State> {
    let pair = peer.is_some() && ty != Ty::Dgram || peer == Some(Addr::Unnamed);
    Some(match role {
        role::FRESH => State::Fresh,
        role::BOUND => State::Bound {
            addr: local,
            rd: *hs.first()?,
        },
        role::LISTENING => State::Listening {
            addr: local,
            rd: *hs.first()?,
        },
        role::MSG_PAIR => State::Msg(MsgEnd {
            rx: *hs.first()?,
            tx: hs[0],
            pair,
            local,
            peer,
        }),
        role::MSG_SPLIT => State::Msg(MsgEnd {
            rx: *hs.first()?,
            tx: *hs.get(1)?,
            pair: false,
            local,
            peer,
        }),
        role::MSG_RX => State::Msg(MsgEnd {
            rx: *hs.first()?,
            tx: 0,
            pair: false,
            local,
            peer: None,
        }),
        role::MSG_TX => State::Msg(MsgEnd {
            rx: 0,
            tx: *hs.first()?,
            pair: false,
            local,
            peer,
        }),
        role::MSG_NONE => State::Msg(MsgEnd {
            rx: 0,
            tx: 0,
            pair: false,
            local,
            peer: None,
        }),
        _ => return None,
    })
}

/// While set, every look at a record fails with ENOMEM (a test makes the handle table "full": a waiter's look must fail its call, not sleep).
static FAIL_LOOKS: AtomicBool = AtomicBool::new(false);

/// Make the looks at records fail (`on` non-zero) or work again (a test).
#[no_mangle]
pub extern "C" fn __os_unix_fail_looks(on: c_int) {
    FAIL_LOOKS.store(on != 0, Ordering::SeqCst);
}

/// How often a receive that waits for a name has come out of its wait (a test reads it: a detach must end the wait, so that the receive binds again).
static NAME_WAKES: AtomicU64 = AtomicU64::new(0);

/// The waits for a name that have ended (a test reads it).
#[no_mangle]
pub extern "C" fn __os_unix_name_wakes() -> core::ffi::c_ulong {
    NAME_WAKES.load(Ordering::SeqCst) as core::ffi::c_ulong
}

/// Detach the description of `fd` from its record, as a service that failed a call does (a test makes it happen on demand). `0`, or `-1` for a descriptor that is not a Unix socket.
#[no_mangle]
pub extern "C" fn __os_unix_detach(fd: c_int) -> c_int {
    let _entry = crate::sig::enter();
    match crate::fd::unix_of(fd) {
        Some(u) => {
            u.detach();
            0
        }
        None => -1,
    }
}

/// The server's end of the record `__os_unix_test_record` made (0: none).
static TEST_SERVER: AtomicU64 = AtomicU64::new(0);

/// Give the description of `fd` a record of the test's own: a channel whose server end the test holds (a test closes it with `__os_unix_test_record_gone`, as a server that died).
/// `0`, or `-1` for a descriptor that is not a Unix socket, one that has a record already, or no room.
#[no_mangle]
pub extern "C" fn __os_unix_test_record(fd: c_int) -> c_int {
    let _entry = crate::sig::enter();
    let Some(u) = crate::fd::unix_of(fd) else {
        return -1;
    };
    if u.share().is_err() || u.rec.load(Ordering::SeqCst) != 0 {
        return -1;
    }
    let c = rt::sys::channel_create();
    if c.status != 0 {
        return -1;
    }
    // (version 1 of the record, parked as the service does: a record whose queue is empty is unusable)
    let parked = u
        .record_of_local(true)
        .ok()
        .and_then(|(body, _)| proto::unixrec::encode_parked(1, &body).ok());
    let Some(parked) = parked else {
        rt::sys::handle_close(c.a1 as u64);
        rt::sys::handle_close(c.a2 as u64);
        return -1;
    };
    if rt::sys::channel_write(
        c.a2 as u64,
        parked.as_ptr(),
        parked.len(),
        core::ptr::null(),
        0,
    )
    .status
        != 0
    {
        rt::sys::handle_close(c.a1 as u64);
        rt::sys::handle_close(c.a2 as u64);
        return -1;
    }
    {
        let _g = u.st.lock();
        u.rec.store(c.a1 as u64, Ordering::SeqCst);
        u.rec_ver.store(1, Ordering::SeqCst);
        u.rec_serial.store(0, Ordering::SeqCst);
    }
    // (a second call closes the server's end the first call kept: a description that still holds that first record (a second call on another descriptor) sees PEER_CLOSED on it; tests
    // use one at a time)
    let old = TEST_SERVER.swap(c.a2 as u64, Ordering::SeqCst);
    if old != 0 {
        rt::sys::handle_close(old);
    }
    // (a receive that waits is told the record came, as `cross` tells it)
    u.flags.ring_moved();
    u.changed();
    0
}

/// Close the server's end of the record `__os_unix_test_record` made.
#[no_mangle]
pub extern "C" fn __os_unix_test_record_gone() {
    let h = TEST_SERVER.swap(0, Ordering::SeqCst);
    if h != 0 {
        rt::sys::handle_close(h);
    }
}

/// How many record handles the description keeps after detaches (a test reads it: each detach keeps its own). `-1` for a descriptor that is not a Unix socket.
#[no_mangle]
pub extern "C" fn __os_unix_retired_records(fd: c_int) -> core::ffi::c_long {
    let _entry = crate::sig::enter();
    crate::fd::unix_of(fd).map_or(-1, |u| u.rec_old.lock().len() as core::ffi::c_long)
}

/// How many messages the queue of the record's channel `R` holds (a test reads it: the trim keeps it to the newest state and at most one older). `-1` for a descriptor that is not a
/// Unix socket or whose description has no record.
#[no_mangle]
pub extern "C" fn __os_unix_record_queue(fd: c_int) -> core::ffi::c_long {
    let _entry = crate::sig::enter();
    let Some(u) = crate::fd::unix_of(fd) else {
        return -1;
    };
    let r = u.rec.load(Ordering::SeqCst);
    if r == 0 {
        return -1;
    }
    rt::sys::channel_record(r).map_or(-1, |i| i.queued_messages as core::ffi::c_long)
}

pub type UnixRef = Arc<UnixObj>;

/// What `give_record` passes up for a program with no record service (not an errno).
const UNAVAILABLE: c_int = -0x756e;

// ---------------------------------------------------------------------------------------------------------- creation

/// `socket(AF_UNIX, ty, protocol)`.
pub fn socket(ty: c_int, protocol: c_int) -> c_int {
    let (t, nonblock) = match unixshim::check_socket_args(ty, protocol) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    let u = UnixObj::new(t, nonblock, State::Fresh, Vec::new());
    match fd::install_cx(Entry::Unix(u), ty & sockshim::SOCK_CLOEXEC != 0) {
        Ok(n) => n,
        Err(e) => fail(e),
    }
}

/// `socketpair(AF_UNIX, ty, 0)`: a stream pair is a kernel socket pair made to carry rights (SKT8, OD464), a datagram or sequenced-packet pair a channel pair.
pub unsafe fn socketpair(ty: c_int, protocol: c_int, fds: *mut c_int) -> c_int {
    let (t, nonblock) = match unixshim::check_socket_args(ty, protocol) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    let ends = match make_pair(t, nonblock) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let (a, b) = ends;
    // (both ends are this process's)
    for end in [&a, &b] {
        *end.cred.lock() = Cred::Known(crate::sig::getpid() as u32);
    }
    let cloexec = ty & sockshim::SOCK_CLOEXEC != 0;
    let first = match fd::install_cx(Entry::Unix(a), cloexec) {
        Ok(n) => n,
        Err(e) => return fail(e),
    };
    match fd::install_cx(Entry::Unix(b), cloexec) {
        Ok(n) => {
            *fds = first;
            *fds.add(1) = n;
            0
        }
        Err(e) => {
            fd::close_quietly(first);
            fail(e)
        }
    }
}

fn make_pair(t: Ty, nonblock: bool) -> Result<(UnixRef, UnixRef), c_int> {
    match t {
        Ty::Stream => {
            let (s0, s1) = make_stream_halves()?;
            let mk = |h: u64| {
                let u = UnixObj::new(Ty::Stream, nonblock, State::Fresh, Vec::new());
                let s = fd::pair_stream(h, nonblock, u.uid);
                u.st.lock().state = State::Stream(StreamEnd {
                    s,
                    local: Addr::Unnamed,
                    peer: Addr::Unnamed,
                });
                u
            };
            Ok((mk(s0), mk(s1)))
        }
        _ => {
            let c = rt::sys::channel_create();
            if c.status != 0 {
                return Err(EMFILE);
            }
            let (h0, h1) = (c.a1 as u64, c.a2 as u64);
            let mk = |h: u64| {
                UnixObj::new(
                    t,
                    nonblock,
                    State::Msg(MsgEnd {
                        rx: h,
                        tx: h,
                        pair: true,
                        local: Addr::Unnamed,
                        peer: Some(Addr::Unnamed),
                    }),
                    alloc::vec![h],
                )
            };
            Ok((mk(h0), mk(h1)))
        }
    }
}

/// The halves of a stream connection: two kernel sockets made to carry rights (`socket_create` with `RIGHTS`: each end holds a ring of rights records, and the maker, the connector, pays
/// for both). Nothing is left open on a failure.
fn make_stream_halves() -> Result<(u64, u64), c_int> {
    let s = rt::sys::socket_create_flags(0, rt::abi::socket_create_flags::RIGHTS);
    if s.status != 0 {
        return Err(EMFILE);
    }
    Ok((s.a1 as u64, s.a2 as u64))
}

// ---------------------------------------------------------------------------------------------------------- waiting

/// Wait on `items` until one has a signal, `deadline` passes or a handler runs (`socket::wait_on`, with several objects).
fn wait_items(items: &[(u64, u32)], deadline: u64, ms: u64) -> Result<(), c_int> {
    match crate::sig::wait_any(items, deadline, ms == 0) {
        crate::sig::Wait::Ready(_) => Ok(()),
        crate::sig::Wait::Timeout => Err(EAGAIN),
        crate::sig::Wait::Interrupted => Err(EINTR),
        crate::sig::Wait::NoRoom => Err(ENOMEM),
    }
}

fn signals_of(h: u64) -> u32 {
    rt::sys::object_signals(h).a1 as u32
}

// ---------------------------------------------------------------------------------------------------------- the one-time probe

/// What the kernel's queue costs, learned once: `(least capacity, cost of a stream's hello, cost of a sequenced-packet's)`. The least capacity is the smallest that
/// `channel_set_capacity` accepts (found by halving, on a scratch channel); a hello's cost is what a scratch channel's queue reports for one message of the hello's shape.
static PROBED: AtomicU64 = AtomicU64::new(0);
static MIN_CAPACITY: AtomicU64 = AtomicU64::new(0);
static HELLO_COST: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

fn probe() -> Result<(), c_int> {
    if PROBED.load(Ordering::Acquire) != 0 {
        return Ok(());
    }
    let c = rt::sys::channel_create();
    if c.status != 0 {
        return Err(EMFILE);
    }
    let (w, r) = (c.a1 as u64, c.a2 as u64);
    let result = (|| -> Result<(), c_int> {
        // the least capacity: the smallest the kernel accepts
        let (mut lo, mut hi) = (1u64, 1u64 << 20);
        if rt::sys::channel_set_capacity(r, hi).status != 0 {
            return Err(ENOBUFS);
        }
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if rt::sys::channel_set_capacity(r, mid).status == 0 {
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
        MIN_CAPACITY.store(lo, Ordering::Relaxed);
        // the cost of a hello: one message of the hello's size with its handles, in the queue of `r`
        let hello = [0u8; unixshim::HELLO_BYTES];
        for (i, kind) in [HelloKind::Stream, HelloKind::SeqPacket]
            .into_iter()
            .enumerate()
        {
            // (a connect's ticket rides with it: SGN7)
            let n = kind.handles() + 1;
            let mut hs = [0u64; 3];
            let mut made = 0;
            for slot in hs.iter_mut().take(n) {
                let e = rt::sys::event_create();
                if e.status != 0 {
                    for &h in &hs[..made] {
                        rt::sys::handle_close(h);
                    }
                    return Err(EMFILE);
                }
                *slot = e.a1 as u64;
                made += 1;
            }
            let wr = rt::sys::channel_write(w, hello.as_ptr(), hello.len(), hs.as_ptr(), n);
            if wr.status != 0 {
                for &h in &hs[..made] {
                    rt::sys::handle_close(h);
                }
                return Err(ENOBUFS);
            }
            let cost = rt::sys::channel_record(r)
                .map(|i| i.queued_cost)
                .map_err(|_| ENOBUFS)?;
            HELLO_COST[i].store(cost, Ordering::Relaxed);
            // (take the message out again, closing what it carried)
            let mut b = [0u8; unixshim::HELLO_BYTES];
            let mut got = [0u64; 3];
            let rd = rt::sys::channel_read(r, b.as_mut_ptr(), b.len(), got.as_mut_ptr(), 3);
            if rd.status == 0 {
                for &h in &got[..rd.a2.min(3)] {
                    rt::sys::handle_close(h);
                }
            }
        }
        Ok(())
    })();
    rt::sys::handle_close(w);
    rt::sys::handle_close(r);
    result?;
    PROBED.store(1, Ordering::Release);
    Ok(())
}

// ---------------------------------------------------------------------------------------------------------- bind and listen

fn addr_arg(addr: *const c_void, len: u32) -> Result<Addr, c_int> {
    if addr.is_null() {
        return Err(EFAULT);
    }
    if len as usize > unixshim::SOCKADDR_UN_MAX {
        return Err(EINVAL);
    }
    // SAFETY: the caller's buffer of `len` bytes (a bad address faults the program).
    let b = unsafe { core::slice::from_raw_parts(addr as *const u8, len as usize) };
    unixshim::parse_sockaddr_un(b)
}

/// The name an `bind` to the unnamed address makes (Linux's autobind): an abstract name of five hex digits, tried again while taken.
fn autobind_name(n: u32) -> Addr {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut v = alloc::vec![0u8];
    for shift in (0..5).rev() {
        v.push(HEX[((n >> (shift * 4)) & 15) as usize]);
    }
    Addr::Abstract(v)
}

/// `bind(fd, addr, len)`.
pub unsafe fn bind(u: &UnixRef, addr: *const c_void, len: u32) -> c_int {
    let a = match addr_arg(addr, len) {
        Ok(a) => a,
        Err(e) => return fail(e),
    };
    let _ctl = u.ctl.lock();
    // (the record's claim, if the description has one: no other holder binds, listens or connects it until this call has said what it did)
    let claim = match u.begin() {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    // (a socket that has no name yet may be bound whatever else it is, as on Linux (`unix_bind` looks at the name alone): a datagram socket that was connected, a connected
    // stream and a sequenced-packet or stream pair's end, which no one can then connect to, as they are not listening. A datagram pair's end is the one kind that is not: it would
    // have to read two channels, its pair's and the name's)
    let bindable = match &u.state_here() {
        State::Fresh => true,
        State::Msg(m) => {
            if u.ty == Ty::Dgram {
                m.rx == 0 && !m.pair
            } else {
                m.local == Addr::Unnamed
            }
        }
        State::Stream(e) => e.local == Addr::Unnamed,
        _ => false,
    };
    if !bindable {
        return fail(EINVAL);
    }
    let made = if a == Addr::Unnamed {
        // (a 20-bit space, started where the clock is: another socket's name is skipped)
        let start = (now() as u32) & 0xf_ffff;
        let mut found = Err(EADDRINUSE);
        for i in 0..64u32 {
            let name = autobind_name(start.wrapping_add(i) & 0xf_ffff);
            match make_bound(u, &name) {
                Err(EADDRINUSE) => continue,
                r => {
                    found = r.map(|_| ());
                    break;
                }
            }
        }
        found
    } else {
        make_bound(u, &a).map(|_| ())
    };
    match made {
        Ok(()) => match u.finish(claim) {
            Ok(()) => {
                // (a receive that waits for the socket to have a name hears that it has: from `unixd`, which flips the change bit of the record's channel in the commit, when the
                // description has a record, so that a holder killed from here on leaves no receive asleep; the "bound" bit of the event is the latch of a description with none)
                if u.rec.load(Ordering::SeqCst) == 0 {
                    u.flags.ring_bound();
                }
                0
            }
            Err(e) => fail(e),
        },
        Err(e) => fail(e),
    }
}

/// Make the channel and the node of `a` and the socket's state. The caller holds `ctl`.
fn make_bound(u: &UnixRef, a: &Addr) -> Result<(), c_int> {
    let c = rt::sys::channel_create();
    if c.status != 0 {
        return Err(EMFILE);
    }
    let (rd, w) = (c.a1 as u64, c.a2 as u64);
    // the node's end: write, wait, inspect, signal-peer, transfer and duplicate, never read
    let d = rt::sys::handle_duplicate(w, NODE_RIGHTS);
    rt::sys::handle_close(w);
    if d.status != 0 {
        rt::sys::handle_close(rd);
        return Err(EMFILE);
    }
    // (`MKSOCK` takes the handle, success or not)
    if let Err(e) = fd::bind_node(a, u.ty.node_type(), d.a1 as u64) {
        rt::sys::handle_close(rd);
        return Err(e);
    }
    let mut g = u.st.lock();
    g.owned.push(rd);
    // (a socket that is already connected keeps its connection and takes the name)
    match &mut g.state {
        State::Stream(e) => {
            e.local = a.clone();
            drop(g);
            u.changed();
            return Ok(());
        }
        State::Msg(m) if u.ty != Ty::Dgram => {
            m.local = a.clone();
            drop(g);
            u.changed();
            return Ok(());
        }
        _ => {}
    }
    g.state = if u.ty.is_message() && u.ty == Ty::Dgram {
        // (the peer it was connected to, if it was, stays)
        let (tx, peer) = match &g.state {
            State::Msg(m) => (m.tx, m.peer.clone()),
            _ => (0, None),
        };
        State::Msg(MsgEnd {
            rx: rd,
            tx,
            pair: false,
            local: a.clone(),
            peer,
        })
    } else {
        State::Bound {
            addr: a.clone(),
            rd,
        }
    };
    drop(g);
    u.changed();
    Ok(())
}

/// `listen(fd, backlog)`.
pub fn listen(u: &UnixRef, backlog: c_int) -> c_int {
    if u.ty == Ty::Dgram {
        return fail(EOPNOTSUPP);
    }
    let _ctl = u.ctl.lock();
    let claim = match u.begin() {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let (addr, rd) = match u.state_here() {
        State::Bound { addr, rd } | State::Listening { addr, rd } => (addr, rd),
        _ => return fail(EINVAL),
    };
    if let Err(e) = probe() {
        return fail(e);
    }
    let kind = HelloKind::of_ty(u.ty).unwrap_or(HelloKind::Stream);
    let cost = HELLO_COST[match kind {
        HelloKind::Stream => 0,
        HelloKind::SeqPacket => 1,
    }]
    .load(Ordering::Relaxed);
    let cap = unixshim::capacity_for(
        unixshim::clamp_backlog(backlog),
        cost,
        MIN_CAPACITY.load(Ordering::Relaxed),
    );
    if rt::sys::channel_set_capacity(rd, cap).status != 0 {
        return fail(ENOBUFS);
    }
    // (who listens, for those who connect from now on: before they are let)
    match crate::peercred::listening(rd) {
        Ok(h) => {
            let old = u.listening.swap(h, Ordering::SeqCst);
            if old != 0 {
                rt::sys::handle_close(old);
            }
        }
        Err(_) => return fail(ENOBUFS),
    }
    // (the "listening" bit: for those who hold the write end)
    if rt::sys::object_signal_peer(rd, 0, bits::LISTENING).status != 0 {
        return fail(ENOBUFS);
    }
    u.st.lock().state = State::Listening { addr, rd };
    if let Err(e) = u.finish(claim) {
        return fail(e);
    }
    u.changed();
    0
}

// ---------------------------------------------------------------------------------------------------------- connect

/// What `connect` and `sendto` get from a name: the node's type and a duplicate of its channel's write end.
fn reach(a: &Addr) -> Result<(Ty, u64), c_int> {
    let (ty, h) = fd::connect_node(a)?;
    match Ty::of_node_type(ty) {
        Some(t) => Ok((t, h)),
        None => {
            rt::sys::handle_close(h);
            Err(ECONNREFUSED)
        }
    }
}

/// `connect(fd, addr, len)`.
pub unsafe fn connect(u: &UnixRef, addr: *const c_void, len: u32) -> c_int {
    // (a datagram socket's `AF_UNSPEC` disconnects it)
    if u.ty == Ty::Dgram && !addr.is_null() && len >= 2 {
        let fam = core::ptr::read_unaligned(addr as *const u16);
        if fam == 0 {
            return disconnect(u);
        }
    }
    let a = match addr_arg(addr, len).and_then(Addr::named) {
        Ok(a) => a,
        Err(e) => return fail(e),
    };
    let ctl = u.ctl.lock();
    match u.state() {
        State::Stream(_) => return fail(EISCONN),
        State::Listening { .. } => return fail(EINVAL),
        State::Msg(m) if m.pair => return fail(EISCONN),
        _ => {}
    }
    let (ty, w) = match reach(&a) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    if ty != u.ty {
        rt::sys::handle_close(w);
        return fail(EPROTOTYPE);
    }
    if u.ty == Ty::Dgram {
        return connect_dgram(u, &a, w);
    }
    // a stream or sequenced-packet connect: the writer waits for room in the listener's queue, then writes the hello
    drop(ctl);
    let r = connect_stream(u, &a, w);
    rt::sys::handle_close(w);
    match r {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

fn disconnect(u: &UnixRef) -> c_int {
    let _ctl = u.ctl.lock();
    let claim = match u.begin() {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let mut g = u.st.lock();
    if let State::Msg(m) = &mut g.state {
        if !m.pair && m.tx != 0 {
            let old = m.tx;
            m.tx = 0;
            m.peer = None;
            g.retire(old);
        }
    }
    drop(g);
    match u.finish(claim) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

fn connect_dgram(u: &UnixRef, a: &Addr, w: u64) -> c_int {
    if signals_of(w) & sig::PEER_CLOSED != 0 {
        rt::sys::handle_close(w);
        return fail(ECONNREFUSED);
    }
    // (the caller holds `ctl`)
    let claim = match u.begin() {
        Ok(c) => c,
        Err(e) => {
            rt::sys::handle_close(w);
            return fail(e);
        }
    };
    let mut g = u.st.lock();
    g.owned.push(w);
    let (rx, local, old) = match &g.state {
        State::Msg(m) => (m.rx, m.local.clone(), if m.pair { 0 } else { m.tx }),
        _ => (0, Addr::Unnamed, 0),
    };
    g.retire(old);
    g.state = State::Msg(MsgEnd {
        rx,
        tx: w,
        pair: false,
        local,
        peer: Some(a.clone()),
    });
    drop(g);
    if let Err(e) = u.finish(claim) {
        return fail(e);
    }
    u.changed();
    0
}

fn connect_stream(u: &UnixRef, a: &Addr, w: u64) -> Result<(), c_int> {
    let nonblock = u.nonblocking();
    let ms = u.snd_ms.load(Ordering::Relaxed);
    let deadline = deadline_of(ms);
    let local = match u.state() {
        State::Bound { addr, .. } => addr,
        _ => Addr::Unnamed,
    };
    let kind = HelloKind::of_ty(u.ty).ok_or(EOPNOTSUPP)?;
    let hello = unixshim::encode_hello(kind, &local)?;
    loop {
        let s = signals_of(w);
        if s & sig::PEER_CLOSED != 0 || s & bits::LISTENING == 0 {
            return Err(ECONNREFUSED);
        }
        // room: WRITABLE is up while fewer than `backlog + 1` connections wait
        if s & sig::WRITABLE == 0 {
            if nonblock {
                return Err(EAGAIN);
            }
            wait_items(&[(w, sig::WRITABLE | sig::PEER_CLOSED)], deadline, ms)?;
            continue;
        }
        // the connector pays for what it makes
        let mut hs = [0u64; 3];
        let (mine, theirs) = match kind {
            HelloKind::Stream => {
                let (s0, s1) = make_stream_halves()?;
                hs[0] = s1;
                (s0, 0)
            }
            HelloKind::SeqPacket => {
                let c = rt::sys::channel_create();
                if c.status != 0 {
                    return Err(EMFILE);
                }
                hs[0] = c.a2 as u64;
                (c.a1 as u64, 0)
            }
        };
        // (the peer is the listener: asked before the hello is sent, as a server may accept it and stop listening at once)
        let peer = crate::peercred::listener(w);
        // the ticket that names this process to who accepts
        let mut n = kind.handles();
        if let Some(t) = crate::peercred::ticket(w) {
            hs[n] = t;
            n += 1;
        }
        let r = rt::sys::channel_write(w, hello.as_ptr(), hello.len(), hs.as_ptr(), n);
        if r.status != 0 {
            // (nothing was sent: what was made is closed)
            for &h in &hs[..n] {
                rt::sys::handle_close(h);
            }
            rt::sys::handle_close(mine);
            if theirs != 0 {
                rt::sys::handle_close(theirs);
            }
            match Status::from_code(r.status) {
                // a racing connector took the room: wait again
                Some(Status::ShouldWait) => {
                    if nonblock {
                        return Err(EAGAIN);
                    }
                    wait_items(&[(w, sig::WRITABLE | sig::PEER_CLOSED)], deadline, ms)?;
                    continue;
                }
                _ => return Err(unixshim::write_errno(r.status, true)),
            }
        }
        // connected: the halves we kept are the socket's (unless another thread, or another holder, connected it meanwhile: this one's halves go, and its message with them)
        let _ctl = u.ctl.lock();
        let claim = match u.begin() {
            Ok(c) => c,
            Err(e) => {
                rt::sys::handle_close(mine);
                if theirs != 0 {
                    rt::sys::handle_close(theirs);
                }
                return Err(e);
            }
        };
        let mut g = u.st.lock();
        if matches!(g.state, State::Stream(_) | State::Listening { .. })
            || matches!(&g.state, State::Msg(m) if m.pair)
        {
            drop(g);
            rt::sys::handle_close(mine);
            if theirs != 0 {
                rt::sys::handle_close(theirs);
            }
            return Err(EISCONN);
        }
        // (the name is the state's now: a bind by another holder, seen when the claim was taken, is kept)
        let local = match &g.state {
            State::Bound { addr, .. } => addr.clone(),
            State::Msg(m) => m.local.clone(),
            _ => Addr::Unnamed,
        };
        match kind {
            HelloKind::Stream => {
                let end = u.stream_end(mine, local, a.clone());
                g.state = State::Stream(end);
            }
            HelloKind::SeqPacket => {
                g.owned.push(mine);
                g.state = State::Msg(MsgEnd {
                    rx: mine,
                    tx: mine,
                    pair: true,
                    local,
                    peer: Some(a.clone()),
                });
            }
        }
        drop(g);
        *u.cred.lock() = match peer {
            0 => Cred::Unknown,
            p => Cred::Known(p),
        };
        u.finish(claim)?;
        u.changed();
        return Ok(());
    }
}

// ---------------------------------------------------------------------------------------------------------- accept

/// `accept4(fd, addr, len, flags)`. The descriptor is made first, as Linux makes it (`__sys_accept4_file`): a program out of descriptors is `EMFILE` and the
/// connection stays queued for the next `accept`.
pub unsafe fn accept4(u: &UnixRef, addr: *mut c_void, len: *mut u32, flags: c_int) -> c_int {
    let (listener, rd) = match u.state() {
        State::Listening { addr, rd } => (addr, rd),
        _ => return fail(EINVAL),
    };
    let ms = u.rcv_ms.load(Ordering::Relaxed);
    let deadline = deadline_of(ms);
    let nonblock = u.nonblocking();
    // (the number is reserved and nothing is in it until the connection is taken: no other thread can close, duplicate or inherit a half-made socket)
    let slot = match fd::reserve_fd() {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let new = loop {
        match take_hello(rd) {
            Ok(Some((kind, from, [conn, ticket]))) => {
                let made = build_accepted(
                    u,
                    kind,
                    &listener,
                    from,
                    conn,
                    flags & sockshim::SOCK_NONBLOCK != 0,
                );
                match &made {
                    Ok(n) if ticket != 0 => {
                        *n.cred.lock() = Cred::Ticket(ticket, crate::peercred::koid(rd));
                    }
                    _ if ticket != 0 => {
                        rt::sys::handle_close(ticket);
                    }
                    _ => {}
                }
                break made;
            }
            Ok(None) => {
                if nonblock {
                    fd::cancel_reserved(slot);
                    return fail(EAGAIN);
                }
                // READABLE means exactly that a connection waits; any process that holds the listener may take it, and a loser comes back here
                if let Err(e) = wait_items(&[(rd, sig::READABLE)], deadline, ms) {
                    fd::cancel_reserved(slot);
                    return fail(e);
                }
            }
            Err(e) => {
                fd::cancel_reserved(slot);
                return fail(e);
            }
        }
    };
    let new = match new {
        Ok(n) => n,
        Err(e) => {
            fd::cancel_reserved(slot);
            return fail(e);
        }
    };
    if let Some(p) = new.peer_addr() {
        put_addr(addr, len, &p);
    }
    fd::fill_reserved(slot, Entry::Unix(new), flags & sockshim::SOCK_CLOEXEC != 0)
}

/// One hello from the listener's channel: `Ok(None)` when none waits. A message that is not a hello (anything may be written to the node) is dropped, its handles closed.
fn take_hello(rd: u64) -> Result<Option<(HelloKind, Addr, [u64; 2])>, c_int> {
    loop {
        let mut b = [0u8; unixshim::HELLO_BYTES];
        let mut hs = [0u64; rt::abi::limits::MAX_MSG_HANDLES];
        let r = rt::sys::channel_read(rd, b.as_mut_ptr(), b.len(), hs.as_mut_ptr(), hs.len());
        match Status::from_code(r.status) {
            Some(Status::Ok) => {
                let nh = r.a2.min(hs.len());
                let got = &hs[..nh];
                let ok = (r.a1 == unixshim::HELLO_BYTES)
                    .then(|| unixshim::decode_hello(&b))
                    .flatten()
                    // (with the connector's ticket or without it)
                    .filter(|(k, _)| k.handles() == nh || k.handles() + 1 == nh);
                match ok {
                    Some((k, from)) => {
                        let mut out = [0u64; 2];
                        out[..nh].copy_from_slice(got);
                        return Ok(Some((k, from, out)));
                    }
                    None => {
                        for &h in got {
                            rt::sys::handle_close(h);
                        }
                    }
                }
            }
            Some(Status::ShouldWait) => return Ok(None),
            Some(Status::BufferTooSmall) => {
                // a message larger than a hello: read it whole and drop it, or it would stay at the head of the queue for ever
                let mut big: Vec<u8> = Vec::new();
                if big.try_reserve_exact(r.a1.max(1)).is_err() {
                    return Err(ENOMEM);
                }
                big.resize(r.a1.max(1), 0);
                let r2 = rt::sys::channel_read(
                    rd,
                    big.as_mut_ptr(),
                    big.len(),
                    hs.as_mut_ptr(),
                    hs.len(),
                );
                if r2.status == 0 {
                    for &h in &hs[..r2.a2.min(hs.len())] {
                        rt::sys::handle_close(h);
                    }
                }
            }
            Some(Status::PeerClosed) => return Ok(None),
            _ => return Err(unixshim::write_errno(r.status, false)),
        }
    }
}

fn build_accepted(
    l: &UnixRef,
    kind: HelloKind,
    listener: &Addr,
    from: Addr,
    conn: u64,
    nonblock: bool,
) -> Result<UnixRef, c_int> {
    match kind {
        HelloKind::Stream => {
            let u = UnixObj::new(Ty::Stream, nonblock, State::Fresh, Vec::new());
            let s = fd::pair_stream(conn, nonblock, u.uid);
            // (T410: an accepted socket inherits the listener's mark, as on Linux)
            let lw = l.lowat.load(Ordering::Relaxed);
            u.lowat.store(lw, Ordering::Relaxed);
            u.passcred
                .store(l.passcred.load(Ordering::Relaxed), Ordering::Relaxed);
            if lw > 1 {
                let _ = crate::lowat::set(s.h, lw as i32);
            }
            u.st.lock().state = State::Stream(StreamEnd {
                s,
                local: listener.clone(),
                peer: from,
            });
            Ok(u)
        }
        HelloKind::SeqPacket => Ok(UnixObj::new(
            l.ty,
            nonblock,
            State::Msg(MsgEnd {
                rx: conn,
                tx: conn,
                pair: true,
                local: listener.clone(),
                peer: Some(from),
            }),
            alloc::vec![conn],
        )),
    }
}

impl UnixObj {
    /// The peer's `struct ucred`.
    pub(crate) fn peer_cred(&self) -> [u32; 3] {
        let pid = self.cred.lock().pid();
        crate::peercred::ucred(pid)
    }

    pub(crate) fn passes_cred(&self) -> bool {
        self.passcred.load(Ordering::Relaxed)
    }

    fn peer_addr(&self) -> Option<Addr> {
        match &self.st.lock().state {
            State::Stream(e) => Some(e.peer.clone()),
            State::Msg(m) => m.peer.clone(),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------------------------------------- names

/// Write `a` as a `struct sockaddr_un` at `addr`, `*len` bytes of room, and say its whole length in `*len` (as `getsockname` does).
pub(crate) unsafe fn put_addr(addr: *mut c_void, len: *mut u32, a: &Addr) {
    if addr.is_null() || len.is_null() {
        return;
    }
    let b = unixshim::format_sockaddr_un(a);
    let n = (*len as usize).min(b.len());
    core::ptr::copy_nonoverlapping(b.as_ptr(), addr as *mut u8, n);
    *len = b.len() as u32;
}

pub unsafe fn getsockname(u: &UnixRef, addr: *mut c_void, len: *mut u32) -> c_int {
    // (a bind by another holder of a connected socket changes its name too: the record is asked whatever the copy is)
    u.sync_all();
    let a = match u.state_here() {
        State::Fresh => Addr::Unnamed,
        State::Bound { addr, .. } | State::Listening { addr, .. } => addr,
        State::Stream(e) => e.local,
        State::Msg(m) => m.local,
    };
    put_addr(addr, len, &a);
    0
}

pub unsafe fn getpeername(u: &UnixRef, addr: *mut c_void, len: *mut u32) -> c_int {
    u.sync_all();
    match u.peer_addr() {
        Some(p) => {
            put_addr(addr, len, &p);
            0
        }
        None => fail(ENOTCONN),
    }
}

// ---------------------------------------------------------------------------------------------------------- options

pub unsafe fn setsockopt(
    u: &UnixRef,
    level: c_int,
    name: c_int,
    val: *const c_void,
    len: u32,
) -> c_int {
    let bytes: &[u8] = if val.is_null() {
        &[]
    } else {
        core::slice::from_raw_parts(val as *const u8, (len as usize).min(64))
    };
    use sockshim::SetOpt;
    if level == sockshim::opt::SOL_SOCKET && name == SO_PASSCRED {
        if bytes.len() < 4 {
            return fail(EINVAL);
        }
        u.passcred.store(bytes[..4] != [0; 4], Ordering::Relaxed);
        return 0;
    }
    match sockshim::set_option(level, name, bytes) {
        // (a connected stream's reads and writes are the descriptor code's: the timeouts are given to it too)
        Ok(SetOpt::RcvTimeoutMs(ms)) => {
            u.rcv_ms.store(ms, Ordering::Relaxed);
            u.sync_timeouts();
        }
        Ok(SetOpt::SndTimeoutMs(ms)) => {
            u.snd_ms.store(ms, Ordering::Relaxed);
            u.sync_timeouts();
        }
        Ok(SetOpt::SndBuf(v)) => u.sndbuf.store(v, Ordering::Relaxed),
        Ok(SetOpt::RcvBuf(v)) => {
            u.rcvbuf.store(v, Ordering::Relaxed);
            // the kernel queue this end reads from takes the size (twice what was stored, as `getsockopt` reports it)
            let want = u64::from(v).saturating_mul(2);
            match u.state() {
                State::Stream(e) => {
                    let _ = rt::sys::socket_set_capacity(e.s.h, want);
                }
                State::Msg(m) if m.rx != 0 => {
                    let _ = rt::sys::channel_set_capacity(m.rx, want);
                }
                _ => {}
            }
        }
        // (T410: a stream's own end takes the mark, as a TCP socket's does; a message socket keeps none, as Linux's datagram sockets ignore it)
        Ok(SetOpt::RcvLowat(v)) => {
            u.lowat.store(v.max(1) as u32, Ordering::Relaxed);
            if let State::Stream(e) = u.state() {
                if let Err(e) = crate::lowat::set(e.s.h, v) {
                    return fail(e);
                }
            }
        }
        // (TCP's options and the linger have no meaning here, and are accepted as Linux accepts them on a socket that has none)
        Ok(_) => {}
        Err(e) => return fail(e),
    }
    if level == sockshim::opt::SOL_SOCKET && name == sockshim::opt::SO_REUSEADDR {
        u.reuse
            .store(bytes.len() >= 4 && bytes[..4] != [0; 4], Ordering::Relaxed);
    }
    0
}

pub unsafe fn getsockopt(
    u: &UnixRef,
    level: c_int,
    name: c_int,
    val: *mut c_void,
    len: *mut u32,
) -> c_int {
    use sockshim::opt::*;
    if val.is_null() || len.is_null() || (*len as usize) < 4 {
        return fail(EINVAL);
    }
    if level != SOL_SOCKET {
        return fail(ENOPROTOOPT);
    }
    if name == SO_RCVTIMEO || name == SO_SNDTIMEO {
        if (*len as usize) < 16 {
            return fail(EINVAL);
        }
        let ms = if name == SO_RCVTIMEO {
            u.rcv_ms.load(Ordering::Relaxed)
        } else {
            u.snd_ms.load(Ordering::Relaxed)
        };
        let tv = [(ms / 1000) as i64, ((ms % 1000) * 1000) as i64];
        core::ptr::copy_nonoverlapping(tv.as_ptr() as *const u8, val as *mut u8, 16);
        *len = 16;
        return 0;
    }
    if name == SO_PEERCRED {
        let c = u.peer_cred();
        let room = (*len as usize).min(core::mem::size_of_val(&c));
        core::ptr::copy_nonoverlapping(c.as_ptr() as *const u8, val as *mut u8, room);
        *len = room as u32;
        return 0;
    }
    let v: i32 = match name {
        SO_PASSCRED => i32::from(u.passcred.load(Ordering::Relaxed)),
        SO_TYPE => u.ty.socket_type(),
        SO_ERROR => 0,
        SO_ACCEPTCONN => i32::from(matches!(u.state(), State::Listening { .. })),
        SO_DOMAIN => i32::from(unixshim::AF_UNIX),
        SO_PROTOCOL => 0,
        SO_REUSEADDR => i32::from(u.reuse.load(Ordering::Relaxed)),
        SO_RCVLOWAT => match u.state() {
            State::Stream(e) => crate::lowat::get(e.s.h),
            _ => u.lowat.load(Ordering::Relaxed).max(1) as i32,
        },
        SO_RCVBUF => match u.rcvbuf.load(Ordering::Relaxed) {
            0 => BUF_DEFAULT,
            v => (v as i32).saturating_mul(2),
        },
        SO_SNDBUF => match u.sndbuf.load(Ordering::Relaxed) {
            0 => BUF_DEFAULT,
            v => (v as i32).saturating_mul(2),
        },
        _ => return fail(ENOPROTOOPT),
    };
    core::ptr::copy_nonoverlapping(v.to_ne_bytes().as_ptr(), val as *mut u8, 4);
    *len = 4;
    0
}

// ---------------------------------------------------------------------------------------------------------- shutdown

pub fn shutdown(u: &UnixRef, how: c_int) -> c_int {
    if !(0..=2).contains(&how) {
        return fail(EINVAL);
    }
    let m = match u.state() {
        State::Msg(m) => m,
        // (an unconnected datagram socket has nothing to shut; a stream's own `shutdown` is the stream code's)
        State::Fresh if u.ty == Ty::Dgram => return 0,
        _ => return fail(ENOTCONN),
    };
    if u.ty != Ty::Dgram && !m.pair {
        return fail(ENOTCONN);
    }
    if how == 0 || how == 2 {
        u.flags.set(SHUT_RD, true);
        if m.pair {
            rt::sys::object_signal_peer(m.rx, 0, bits::PEER_SHUT_RD);
        }
    }
    if how >= 1 {
        // (the description's flag: every holder's sends are `EPIPE` from now on)
        u.flags.set(SHUT_WR, true);
        if m.pair {
            // (after the last message this end sent: the peer reads the end once its queue is empty)
            rt::sys::object_signal_peer(m.rx, 0, bits::PEER_SHUT_WR);
        }
    }
    u.changed();
    0
}

// ---------------------------------------------------------------------------------------------------------- messages

/// `MSG_*` the message calls look at.
const MSG_PEEK: c_int = 2;
const MSG_TRUNC: c_int = 0x20;
const MSG_DONTWAIT: c_int = 0x40;
const MSG_NOSIGNAL: c_int = 0x4000;

/// What rides with a message beside its bytes.
#[derive(Default)]
pub(crate) struct Ancillary {
    /// The bundle of rights (SKT8).
    pub(crate) rights: Option<Bundle>,
    /// The sender said who it is (`SCM_CREDENTIALS`, SGN7): a ticket rides with the record.
    pub(crate) cred: bool,
}

/// What a `recvmsg` learns beside its bytes (`socket::RecvInfo`'s unix half).
#[derive(Default)]
pub struct UnixInfo {
    /// The sender's address as `struct sockaddr_un` bytes; empty for an unnamed sender.
    pub from: Vec<u8>,
    pub truncated: bool,
    /// The bundle of rights that came with the message (SKT8), and whether a `MSG_PEEK` met rights that stay queued.
    pub(crate) rights: Option<Bundle>,
    pub(crate) cut: bool,
    /// The sender's PID by the ticket its message carried (0: it carried none, or nothing is asked).
    pub(crate) sender: u32,
}

/// Send `iov` on `u` (`send`, `sendto`, `sendmsg`, `write`): to `to` for a datagram socket that names one.
pub unsafe fn sendv(u: &UnixRef, iov: &[[u64; 2]], flags: c_int, to: Option<Addr>) -> isize {
    sendv_with(u, iov, flags, to, Ancillary::default())
}

/// [`sendv`] of a message that carries rights (SKT8): a message socket's record holds the bundle's handle. The bundle is closed unless the message is sent.
pub(crate) unsafe fn sendv_with(
    u: &UnixRef,
    iov: &[[u64; 2]],
    flags: c_int,
    to: Option<Addr>,
    with: Ancillary,
) -> isize {
    let Some(total) = crate::sig::iov_total(iov) else {
        return failn(EINVAL);
    };
    let dontwait = flags & MSG_DONTWAIT != 0;
    let nosignal = flags & MSG_NOSIGNAL != 0;
    let r = send_inner(u, iov, total, dontwait, to, with);
    if r < 0 && errno::get() == EPIPE && u.ty != Ty::Dgram && !nosignal {
        crate::sig::sigpipe();
        errno::set(EPIPE);
    }
    r
}

unsafe fn send_inner(
    u: &UnixRef,
    iov: &[[u64; 2]],
    total: usize,
    dontwait: bool,
    to: Option<Addr>,
    with: Ancillary,
) -> isize {
    // (the state is copied and the use of its write end counted at one hold: a reconnect then keeps the end open until this send is over)
    let (st, used) = {
        let mut g = u.st.lock();
        let used = matches!(&g.state, State::Msg(m) if !m.pair && m.tx != 0);
        if used {
            g.users += 1;
        }
        (g.state.clone(), used)
    };
    let r = send_inner_with(u, st, iov, total, dontwait, to, with);
    if used {
        u.st.lock().release();
    }
    r
}

unsafe fn send_inner_with(
    u: &UnixRef,
    st: State,
    iov: &[[u64; 2]],
    total: usize,
    dontwait: bool,
    to: Option<Addr>,
    with: Ancillary,
) -> isize {
    let m = match &st {
        State::Msg(m) => Some(m),
        _ => None,
    };
    match (&st, u.ty) {
        // (a stream socket that is not connected, or a listener)
        (State::Stream(_), _) => return failn(EISCONN),
        (_, Ty::Stream) => return failn(if to.is_some() { EOPNOTSUPP } else { ENOTCONN }),
        _ => {}
    }
    let local = m.map_or(Addr::Unnamed, |m| m.local.clone());
    // (a connected sequenced-packet socket ignores the address it is given, `unix_seqpacket_sendmsg`; one that is not connected is ENOTCONN whatever it is given)
    let to = if u.ty == Ty::SeqPacket && m.is_some_and(|m| m.pair) {
        None
    } else {
        to
    };
    // the destination: the name given, or the peer's channel
    let (tx, own_tx) = match (&to, m) {
        (Some(_), None) if u.ty != Ty::Dgram => return failn(ENOTCONN),
        (Some(a), _) => match reach(a) {
            Ok((Ty::Dgram, w)) if u.ty == Ty::Dgram => (w, true),
            Ok((_, w)) => {
                rt::sys::handle_close(w);
                return failn(EPROTOTYPE);
            }
            Err(e) => return failn(e),
        },
        (None, Some(m)) if m.tx != 0 => (m.tx, false),
        (None, _) => {
            // (Linux's AF_UNIX answers ENOTCONN for a datagram socket too: `unix_dgram_sendmsg`)
            return failn(ENOTCONN);
        }
    };
    let r = send_to_channel(
        u,
        tx,
        &local,
        iov,
        total,
        dontwait,
        u.ty == Ty::Dgram,
        // (the peer's `shutdown(SHUT_RD)` is told by the bit on the end of the connected peer, not on the end of another name)
        m.is_some_and(|m| m.pair) && !own_tx,
        with,
    );
    if own_tx {
        rt::sys::handle_close(tx);
    } else if r < 0 && u.ty == Ty::Dgram && errno::get() == ECONNREFUSED {
        // (a connected datagram socket whose peer is gone is refused once and is then not connected, as `unix_dgram_sendmsg` leaves it)
        let mut g = u.st.lock();
        let gone = match &mut g.state {
            State::Msg(m) if m.tx == tx && !m.pair => {
                m.tx = 0;
                m.peer = None;
                true
            }
            _ => false,
        };
        if gone {
            g.retire(tx);
        }
    }
    r
}

#[allow(clippy::too_many_arguments)]
unsafe fn send_to_channel(
    u: &UnixRef,
    tx: u64,
    local: &Addr,
    iov: &[[u64; 2]],
    total: usize,
    dontwait: bool,
    datagram: bool,
    pair: bool,
    with: Ancillary,
) -> isize {
    let mut rights = with.rights;
    if total > unixshim::DGRAM_MAX {
        return failn(EMSGSIZE);
    }
    if u.flags.get(SHUT_WR) {
        return failn(EPIPE);
    }
    // the record: the sender's name, then the bytes (no lock is held while they are copied)
    let mut msg: Vec<u8> = Vec::new();
    if msg
        .try_reserve_exact(unixshim::DGRAM_HEADER_MAX + total)
        .is_err()
    {
        return failn(ENOBUFS);
    }
    if let Err(e) = unixshim::encode_dgram_header(local, &mut msg) {
        return failn(e);
    }
    // (who sends, when the sender says so: a ticket the receiver asks about, last of the message's handles)
    let mut ticket = if with.cred {
        crate::peercred::ticket(tx).map_or(Cred::Unknown, |t| Cred::Ticket(t, 0))
    } else {
        Cred::Unknown
    };
    if matches!(ticket, Cred::Ticket(..)) {
        msg[0] = unixshim::DGRAM_WITH_TICKET;
    }
    // (the bytes are gathered by the kernel: a bad address is EFAULT, as on Linux)
    let head = msg.len();
    msg.resize(head + total, 0);
    if let Err(e) = gather(u, iov, &mut msg[head..]) {
        return failn(e);
    }
    let ms = u.snd_ms.load(Ordering::Relaxed);
    let deadline = deadline_of(ms);
    let nonblock = dontwait || u.nonblocking();
    loop {
        let s = signals_of(tx);
        if pair && s & bits::PEER_SHUT_RD != 0 {
            return failn(EPIPE);
        }
        // (the bundle's handle rides in the record: sent whole or not at all, so a send that waits and tries again does not send the rights twice)
        let mut hs = [0u64; 2];
        let mut n = 0;
        if let Some(b) = &rights {
            hs[n] = b.0;
            n += 1;
        }
        if let Cred::Ticket(t, _) = ticket {
            hs[n] = t;
            n += 1;
        }
        let r = rt::sys::channel_write(tx, msg.as_ptr(), msg.len(), hs.as_ptr(), n);
        match Status::from_code(r.status) {
            Some(Status::Ok) => {
                if let Some(b) = rights.take() {
                    // (the channel's now)
                    let _ = b.into_raw();
                }
                // (and the ticket)
                core::mem::forget(core::mem::replace(&mut ticket, Cred::Unknown));
                return total as isize;
            }
            Some(Status::ShouldWait) => {
                if nonblock {
                    return failn(EAGAIN);
                }
                // a full receiver: wait for room
                if let Err(e) = wait_items(
                    &[(tx, sig::WRITABLE | sig::PEER_CLOSED | bits::PEER_SHUT_RD)],
                    deadline,
                    ms,
                ) {
                    return failn(e);
                }
            }
            Some(Status::PeerClosed) => {
                // (a datagram socket whose peer is gone: ECONNREFUSED, as `unix_dgram_sendmsg` answers; a sequenced-packet or stream one: EPIPE)
                return failn(if datagram { ECONNREFUSED } else { EPIPE });
            }
            _ => return failn(unixshim::write_errno(r.status, false)),
        }
    }
}

/// A message socket's record taken from its channel.
struct Record {
    from: Addr,
    data: Vec<u8>,
    /// The bundle of rights that rode with it (SKT8).
    rights: Option<Bundle>,
    /// A peek met a record that has rights: they stay queued.
    pending: bool,
    /// The sender's ticket, if the message carried one.
    sender: Cred,
}

/// Take one record from `rx`: its sender and bytes, and the bundle that rode with it; `peek` leaves it queued. `Ok(None)`: none waits. A record no sender here would write is dropped (anything
/// may be written to a node's handle), with its handles closed.
fn take_record(rx: u64, peek: bool) -> Result<Option<Record>, c_int> {
    loop {
        let mut hs = [0u64; rt::abi::limits::MAX_MSG_HANDLES];
        // the size first, so that a message of 64 KiB costs a buffer of its own size and a short one a short buffer
        let mut size = 0usize;
        let mut buf: Vec<u8> = Vec::new();
        for _ in 0..4 {
            let want = size.max(64);
            buf.clear();
            if buf.try_reserve_exact(want).is_err() {
                return Err(ENOMEM);
            }
            buf.resize(want, 0);
            let r = if peek {
                rt::sys::channel_peek(rx, buf.as_mut_ptr(), buf.len())
            } else {
                rt::sys::channel_read(rx, buf.as_mut_ptr(), buf.len(), hs.as_mut_ptr(), hs.len())
            };
            match Status::from_code(r.status) {
                Some(Status::Ok) => {
                    let nh = if peek { 0 } else { r.a2.min(hs.len()) };
                    let n = r.a1;
                    if n > buf.len() {
                        // (a peek of a larger message: ask again with room)
                        size = n;
                        continue;
                    }
                    buf.truncate(n);
                    let ticketed = buf.first() == Some(&unixshim::DGRAM_WITH_TICKET);
                    match unixshim::decode_dgram(&buf) {
                        Some((from, at)) => {
                            buf.drain(..at);
                            // (the last handle is the ticket, if the header says so; the first of the rest is the bundle; any other is not
                            // the sender's: closed)
                            let mut nh = nh;
                            let mut sender = Cred::Unknown;
                            if ticketed && nh > 0 {
                                nh -= 1;
                                sender = Cred::Ticket(hs[nh], crate::peercred::koid(rx));
                            }
                            for &h in hs.iter().take(nh).skip(1) {
                                rt::sys::handle_close(h);
                            }
                            return Ok(Some(Record {
                                from,
                                data: buf,
                                rights: (nh > 0).then(|| Bundle(hs[0])),
                                pending: peek && r.a2 > usize::from(ticketed),
                                sender,
                            }));
                        }
                        None => {
                            for &h in &hs[..nh] {
                                rt::sys::handle_close(h);
                            }
                            // junk: take it out of the queue, and look again
                            if peek {
                                let _ = take_record_whole(rx, &mut hs);
                            }
                            break;
                        }
                    }
                }
                Some(Status::BufferTooSmall) => {
                    size = r.a1.max(want * 2);
                    continue;
                }
                Some(Status::ShouldWait | Status::PeerClosed) => return Ok(None),
                _ => return Err(unixshim::write_errno(r.status, false)),
            }
        }
    }
}

/// Read a message of any size from `rx` and drop it, its handles closed.
pub(crate) fn take_record_whole(rx: u64, hs: &mut [u64]) -> bool {
    let mut big: Vec<u8> = Vec::new();
    if big
        .try_reserve_exact(rt::abi::limits::MAX_MSG_BYTES)
        .is_err()
    {
        return false;
    }
    big.resize(rt::abi::limits::MAX_MSG_BYTES, 0);
    let r = rt::sys::channel_read(rx, big.as_mut_ptr(), big.len(), hs.as_mut_ptr(), hs.len());
    if r.status == 0 {
        for &h in &hs[..r.a2.min(hs.len())] {
            rt::sys::handle_close(h);
        }
        return true;
    }
    false
}

/// Receive into `iov` (`recv`, `recvfrom`, `recvmsg`, `read`).
pub unsafe fn recvv(u: &UnixRef, iov: &[[u64; 2]], flags: c_int, info: &mut UnixInfo) -> isize {
    let Some(_total) = crate::sig::iov_total(iov) else {
        return failn(EINVAL);
    };
    let peek = flags & MSG_PEEK != 0;
    let nonblock = flags & MSG_DONTWAIT != 0 || u.nonblocking();
    let ms = u.rcv_ms.load(Ordering::Relaxed);
    let deadline = deadline_of(ms);
    // (the wait for a name: one port for the whole call, made at the first pass that needs it)
    let mut armed: Option<crate::poll::NameWait> = None;
    loop {
        // (the state is read each time round: another thread may bind or connect the socket meanwhile)
        let st = u.state();
        let (rx, mend) = match &st {
            State::Msg(m) => (m.rx, Some(m.clone())),
            State::Stream(_) => return failn(EINVAL), // (the stream code's)
            // (a datagram socket that was never bound or connected has nothing to read from: it waits, or is `EAGAIN`)
            _ if u.ty == Ty::Dgram => (0, None),
            // (`unix_stream_read_generic` answers EINVAL for a stream socket that is not connected, a listener too; `unix_seqpacket_recvmsg` ENOTCONN)
            _ if u.ty == Ty::Stream => return failn(EINVAL),
            _ => return failn(ENOTCONN),
        };
        // (a `shutdown(SHUT_RD)` ends every read)
        if u.flags.get(SHUT_RD) {
            return 0;
        }
        if rx == 0 {
            // an unbound datagram socket that is not connected has nothing to read from, until a holder of it binds it (a thread of this process, or another process: the record says so)
            if nonblock {
                return failn(EAGAIN);
            }
            if let Err(e) = name_pass(u, &mut armed, deadline, ms) {
                return failn(e);
            }
            continue;
        }
        // (the signals are read **before** the queue: the end that was marked before an empty look is the end of the messages)
        let s = match &mend {
            Some(m) => rx_trusted(m, u.ty, signals_of(rx)),
            None => 0,
        };
        match take_record(rx, peek) {
            Ok(Some(Record {
                from,
                data,
                rights,
                pending,
                mut sender,
            })) => {
                let n = match scatter(u, &data, iov) {
                    Ok(n) => n,
                    Err(e) => return failn(e),
                };
                // (a message that has rights gives them whether or not its bytes were all read)
                info.rights = rights;
                info.cut = pending;
                if u.passes_cred() {
                    info.sender = sender.pid();
                }
                info.from = if from == Addr::Unnamed {
                    Vec::new()
                } else {
                    unixshim::format_sockaddr_un(&from)
                };
                info.truncated = n < data.len();
                return if flags & MSG_TRUNC != 0 {
                    data.len() as isize
                } else {
                    n as isize
                };
            }
            Ok(None) => {
                if s & (sig::PEER_CLOSED | bits::PEER_SHUT_WR) != 0 {
                    return 0;
                }
                if nonblock {
                    return failn(EAGAIN);
                }
                // (the description's flags are shared before the wait: a `shutdown(SHUT_RD)` by another thread rings the event)
                if let Err(e) = u.share() {
                    return failn(e);
                }
                let gate = u.flags.gate();
                // (only what `rx_trusted` counts: a level that is not an end must not end the wait, or it would spin)
                let mut items = alloc::vec![(
                    rx,
                    sig::READABLE
                        | mend.as_ref().map_or(0, |m| {
                            rx_trusted(m, u.ty, sig::PEER_CLOSED | bits::PEER_SHUT_WR)
                        })
                )];
                if let Some(b) = gate.shut_rd_binding() {
                    items.push(b);
                }
                if let Err(e) = wait_items(&items, deadline, ms) {
                    return failn(e);
                }
            }
            Err(e) => return failn(e),
        }
    }
}

/// One pass of a receive's wait for a socket that has no name to read from yet: armed, looked again, slept.
fn name_pass(
    u: &UnixRef,
    armed: &mut Option<crate::poll::NameWait>,
    deadline: u64,
    ms: u64,
) -> Result<(), c_int> {
    // (the description's event is made first, the state looked at again, and only then waited on: a bind that was not told of the event wrote the state before it looked for the event,
    // and one that was is heard)
    u.share()?;
    // (the arming protocol, in the order its table says: on the thread's sleep port, **bind** MOVED (and never lower it), the event's levels and what `R` says; then **look**, and a look
    // that fails fails the call: its error is not "nothing new", the packet that woke this pass is taken)
    if armed.is_none() {
        *armed = Some(crate::poll::NameWait::new()?);
    }
    let w = armed.as_ref().unwrap();
    let Some(b) = u.flags.gate().shut_rd_or_bound_binding() else {
        return Err(EMFILE);
    };
    if w.set(2, u.flags.moved_watch().map(|(ev, bit)| (ev, bit, true)))
        .is_err()
        || w.set(0, Some((b.0, b.1, false))).is_err()
        || w.set(1, u.change_watch().map(|(r, m)| (r, m, true)))
            .is_err()
    {
        return Err(ENOMEM);
    }
    match u.state_strict() {
        Ok(st) if !st.is_unbound() => return Ok(()),
        Ok(_) => {}
        Err(e) => return Err(e),
    }
    let waited = w.sleep(deadline, ms == 0);
    NAME_WAKES.fetch_add(1, Ordering::SeqCst);
    waited?;
    Ok(())
}

/// A `stdio` read's wait for such a socket to be given one, as [`recvv`] waits (`SO_RCVTIMEO`, `SA_RESTART`).
pub(crate) fn wait_named(u: &UnixRef, deadline: u64) -> Result<(), c_int> {
    let ms = u.rcv_ms.load(Ordering::Relaxed);
    let mut armed = None;
    while !u.flags.get(SHUT_RD) && u.state().is_unbound() {
        name_pass(u, &mut armed, deadline, ms)?;
    }
    Ok(())
}

/// The deadline of a `stdio` read's wait for a name.
pub(crate) fn name_deadline(u: &UnixRef) -> u64 {
    deadline_of(u.rcv_ms.load(Ordering::Relaxed))
}

/// What a `stdio` stream's transfer over a datagram or sequenced-packet socket waits on, as [`send_msg`] and [`recvv`] do; `Ok(None)`: it has no
/// end yet.
pub(crate) fn stream_wait(
    u: &UnixRef,
    write: bool,
) -> Result<Option<crate::socket::StreamWait>, c_int> {
    let State::Msg(m) = u.state() else {
        return Ok(None);
    };
    let (own, shut, ms) = if write {
        if m.tx == 0 {
            return Ok(None);
        }
        let mask = sig::WRITABLE | sig::PEER_CLOSED | bits::PEER_SHUT_RD;
        ((m.tx, mask), None, u.snd_ms.load(Ordering::Relaxed))
    } else {
        if m.rx == 0 {
            return Ok(None);
        }
        u.share()?;
        let mask = sig::READABLE | rx_trusted(&m, u.ty, sig::PEER_CLOSED | bits::PEER_SHUT_WR);
        let shut = u.flags.gate().shut_rd_binding();
        ((m.rx, mask), shut, u.rcv_ms.load(Ordering::Relaxed))
    };
    let count = 1 + usize::from(shut.is_some());
    Ok(Some((
        [own, shut.unwrap_or((0, 0))],
        count,
        deadline_of(ms),
    )))
}

/// The signals of a message socket's read end that mean something about its peer. On a socket that is not one of a pair (a bound datagram socket) the end's `PEER_CLOSED`
/// is only the node's holders going away and its user bits are set by any connector, so neither is the end of the messages; on a datagram pair a closed peer is not an end
/// either (Linux blocks), an explicit `shutdown` of the peer is.
fn rx_trusted(m: &MsgEnd, ty: Ty, rx: u32) -> u32 {
    if !m.pair {
        rx & !(sig::PEER_CLOSED | bits::PEER_SHUT_WR)
    } else if ty == Ty::Dgram {
        // (a datagram pair's peer going away or shutting its write side tells nothing here: `unix_shutdown` tells only streams and sequenced packets)
        rx & !(sig::PEER_CLOSED | bits::PEER_SHUT_WR)
    } else {
        rx
    }
}

/// `sendto` and `sendmsg` of a socket that is not a connected stream: `name` is the destination (or none).
pub(crate) unsafe fn send_msg(
    u: &UnixRef,
    iov: &[[u64; 2]],
    flags: c_int,
    name: *const c_void,
    namelen: u32,
) -> isize {
    send_msg_with(u, iov, flags, name, namelen, Ancillary::default())
}

/// [`send_msg`] with a bundle of rights (SKT8), which is closed unless the message is sent, or with the sender's credentials.
pub(crate) unsafe fn send_msg_ancillary(
    u: &UnixRef,
    iov: &[[u64; 2]],
    flags: c_int,
    name: *const c_void,
    namelen: u32,
    with: Ancillary,
) -> isize {
    send_msg_with(u, iov, flags, name, namelen, with)
}

unsafe fn send_msg_with(
    u: &UnixRef,
    iov: &[[u64; 2]],
    flags: c_int,
    name: *const c_void,
    namelen: u32,
    with: Ancillary,
) -> isize {
    let (dontwait, nosignal) = match crate::socket::send_flags(flags) {
        Ok(f) => f,
        Err(e) => return failn(e),
    };
    let to = if name.is_null() || namelen == 0 {
        None
    } else {
        match addr_arg(name, namelen).and_then(Addr::named) {
            Ok(a) => Some(a),
            Err(e) => return failn(e),
        }
    };
    sendv_with(
        u,
        iov,
        if dontwait { MSG_DONTWAIT } else { 0 } | if nosignal { MSG_NOSIGNAL } else { 0 },
        to,
        with,
    )
}

/// `recvfrom` and `recvmsg` of a socket that is not a connected stream: the sender's name goes to `name` (`*namelen` bytes of room; 0 when the sender has none). The second is whether the
/// message was cut.
pub(crate) unsafe fn recv_msg(
    u: &UnixRef,
    iov: &[[u64; 2]],
    flags: c_int,
    name: *mut c_void,
    namelen: *mut u32,
) -> (isize, bool) {
    let (r, info) = recv_msg_full(u, iov, flags, name, namelen);
    (r, info.truncated)
}

/// [`recv_msg`] with what came with the message (SKT8): the bundle of rights, or that a peek met them.
pub(crate) unsafe fn recv_msg_full(
    u: &UnixRef,
    iov: &[[u64; 2]],
    flags: c_int,
    name: *mut c_void,
    namelen: *mut u32,
) -> (isize, UnixInfo) {
    let mut info = UnixInfo::default();
    if let Err(e) = crate::socket::recv_flags(flags) {
        return (failn(e), info);
    }
    let r = recvv(u, iov, flags, &mut info);
    if r >= 0 && !name.is_null() && !namelen.is_null() {
        let n = (*namelen as usize).min(info.from.len());
        core::ptr::copy_nonoverlapping(info.from.as_ptr(), name as *mut u8, n);
        *namelen = info.from.len() as u32;
    }
    (r, info)
}

/// `read` and `write` of a descriptor of a socket that is not a connected stream.
pub unsafe fn read(u: &UnixRef, buf: *mut c_void, n: usize) -> isize {
    let iov = [[buf as u64, n as u64]];
    let mut info = UnixInfo::default();
    if matches!(
        u.state(),
        State::Stream(_) | State::Fresh | State::Bound { .. } | State::Listening { .. }
    ) && u.ty == Ty::Stream
    {
        return failn(EINVAL);
    }
    recvv(u, &iov, 0, &mut info)
}

pub unsafe fn write(u: &UnixRef, buf: *const c_void, n: usize) -> isize {
    let iov = [[buf as u64, n as u64]];
    sendv(u, &iov, 0, None)
}

// ---------------------------------------------------------------------------------------------------------- fcntl, ioctl

pub fn fcntl(u: &UnixRef, cmd: c_int, arg: c_int) -> c_int {
    const O_NONBLOCK: c_int = 0o4000;
    match cmd {
        3 => 2 | if u.nonblocking() { O_NONBLOCK } else { 0 },
        4 => {
            u.flags.set(NONBLOCK, arg & O_NONBLOCK != 0);
            0
        }
        1 | 2 => 0,
        _ => fail(EINVAL),
    }
}

/// `FIONREAD` (`outq` false) and `SIOCOUTQ`: a message socket's `FIONREAD` is the size of the next message's bytes, its `SIOCOUTQ` 0 (a send is one message to the peer's queue); a socket that
/// is not connected holds nothing.
pub fn count(u: &UnixRef, outq: bool) -> Result<c_int, c_int> {
    match u.state() {
        State::Msg(m) if m.rx != 0 => {
            if outq {
                return Ok(0);
            }
            let mut probe = [0u8; unixshim::DGRAM_HEADER_MAX];
            let r = rt::sys::channel_peek(m.rx, probe.as_mut_ptr(), probe.len());
            if r.status != 0 {
                return Ok(0);
            }
            let header =
                unixshim::decode_dgram(&probe[..r.a1.min(probe.len())]).map_or(0, |(_, at)| at);
            Ok(r.a1.saturating_sub(header).min(c_int::MAX as usize) as c_int)
        }
        State::Listening { .. } => Err(EINVAL),
        _ => Ok(0),
    }
}

// ---------------------------------------------------------------------------------------------------------- poll

/// What `poll` and epoll are told of the socket, asked for `want`.
pub fn look(u: &UnixObj, want: i16, edge: bool) -> Result<Look, c_int> {
    // (a state that another holder may change is watched on the record's channel `R`, whose change bits `unixd` raises in each commit, whoever made it: the set binds both EDGE and keeps the
    // binding (see the arming protocol on `change_binding`), so that every commit after its first bind is a packet, whenever the look was. A description with no record yet is told of the one it is given: `cross` rings its
    // watchers)
    let changed = if u.st.lock().state.is_provisional(u.ty) {
        u.share()?;
        u.change_watch()
    } else {
        None
    };
    // (a look that fails is ENOMEM to a poll or an epoll set, whatever its cause: Linux answers nothing else from them. A bad queue, which only a maker that keeps a duplicate of the
    // server's end can make (OD468), is EIO to a receive, and a look that failed here is looked at again by the next)
    let st = u.state_strict().map_err(|_| ENOMEM)?;
    let local = Local {
        shut_rd: u.flags.get(SHUT_RD),
        shut_wr: u.flags.get(SHUT_WR),
        ..Local::default()
    };
    let changed = changed.filter(|_| st.is_provisional(u.ty));
    match st {
        State::Stream(e) => Ok(e.s.look(want, edge)),
        State::Fresh | State::Bound { .. } => {
            // (a stream that was never connected is hung up; a datagram socket can always send)
            let now = if u.ty == Ty::Dgram {
                sockshim::POLLOUT
            } else {
                sockshim::POLLOUT | sockshim::POLLHUP
            };
            Ok(Look {
                now,
                always: now,
                watch: changed
                    .map(|(object, mask)| Watch {
                        object,
                        mask,
                        edge: true,
                    })
                    .into_iter()
                    .collect(),
                marks: None,
            })
        }
        State::Listening { rd, .. } => {
            let (rxm, _) = unixshim::signals_to_watch(MsgKind::Listener, want, false, local);
            let rx = signals_of(rd);
            Ok(Look {
                now: unixshim::events(MsgKind::Listener, rx, None, local),
                always: 0,
                watch: alloc::vec![Watch {
                    object: rd,
                    mask: rxm,
                    edge: false,
                }],
                marks: None,
            })
        }
        State::Msg(m) => {
            let has_tx = m.tx != 0;
            let (rxm, txm) = unixshim::signals_to_watch(MsgKind::Message, want, has_tx, local);
            let rx = if m.rx != 0 {
                rx_trusted(&m, u.ty, signals_of(m.rx))
            } else {
                0
            };
            let tx = has_tx.then(|| signals_of(m.tx));
            let mut watch = Vec::new();
            if m.rx != 0 && m.rx == m.tx {
                // (a pair's one handle carries both directions' signals: one binding)
                if rxm | txm != 0 {
                    watch.push(Watch {
                        object: m.rx,
                        mask: rxm | txm,
                        edge: false,
                    });
                }
            } else {
                if m.rx != 0 && rxm != 0 {
                    watch.push(Watch {
                        object: m.rx,
                        mask: rxm,
                        edge: false,
                    });
                }
                if has_tx && txm != 0 {
                    watch.push(Watch {
                        object: m.tx,
                        mask: txm,
                        edge: false,
                    });
                }
            }
            if let Some((object, mask)) = changed {
                watch.push(Watch {
                    object,
                    mask,
                    edge: true,
                });
            }
            // (a `shutdown(SHUT_RD)` by another process that holds the socket: its event says so)
            if !local.shut_rd {
                if let Some((object, mask)) = u.flags.gate().shut_rd_binding() {
                    watch.push(Watch {
                        object,
                        mask,
                        edge: false,
                    });
                }
            }
            Ok(Look {
                now: unixshim::events(MsgKind::Message, rx, tx, local),
                always: unixshim::events(MsgKind::Message, 0, has_tx.then_some(0), local),
                watch,
                marks: None,
            })
        }
    }
}

// ---------------------------------------------------------------------------------------------------------- the bundle (DSC2)

/// What a description is, for a bundle record: `(role, local, peer, handles)`. `handles` are the ones a duplicate is made of, in the record's order.
pub(crate) struct Described {
    pub role: u8,
    pub local: Addr,
    pub peer: Option<Addr>,
    pub handles: [u64; 2],
}

pub(crate) mod role {
    pub const FRESH: u8 = 0;
    pub const BOUND: u8 = 1;
    pub const LISTENING: u8 = 2;
    pub const STREAM: u8 = 3;
    pub const MSG_PAIR: u8 = 4;
    pub const MSG_SPLIT: u8 = 5;
    pub const MSG_RX: u8 = 6;
    pub const MSG_TX: u8 = 7;
    pub const MSG_NONE: u8 = 8;
}

impl UnixObj {
    /// What the description is, for a bundle record: what the copy holds, as of now. A description with a record has the role's record bit ([`fdbundle::UNIX_RECORD`]) and its
    /// [`Self::record_handle`] after the role's handles, so that the receiver holds it too.
    pub(crate) fn describe(&self) -> Described {
        self.sync();
        let mut d = self.describe_local();
        if self.rec.load(Ordering::SeqCst) != 0 {
            d.role |= fdbundle::UNIX_RECORD;
        }
        d
    }

    /// The record's handle `R` (0 for none).
    pub(crate) fn record_handle(&self) -> u64 {
        self.rec.load(Ordering::SeqCst)
    }

    /// What this copy of the state is, in the record's terms.
    fn describe_local(&self) -> Described {
        match self.state_here() {
            State::Fresh => Described {
                role: role::FRESH,
                local: Addr::Unnamed,
                peer: None,
                handles: [0; 2],
            },
            State::Bound { addr, rd } => Described {
                role: role::BOUND,
                local: addr,
                peer: None,
                handles: [rd, 0],
            },
            State::Listening { addr, rd } => Described {
                role: role::LISTENING,
                local: addr,
                peer: None,
                handles: [rd, 0],
            },
            State::Stream(e) => Described {
                role: role::STREAM,
                local: e.local,
                peer: Some(e.peer),
                handles: [e.s.h, 0],
            },
            State::Msg(m) => {
                let (role, handles) = match (m.rx, m.tx) {
                    (0, 0) => (role::MSG_NONE, [0, 0]),
                    (a, b) if a == b => (role::MSG_PAIR, [a, 0]),
                    (a, 0) => (role::MSG_RX, [a, 0]),
                    (0, b) => (role::MSG_TX, [b, 0]),
                    (a, b) => (role::MSG_SPLIT, [a, b]),
                };
                Described {
                    role,
                    local: m.local,
                    peer: m.peer,
                    handles,
                }
            }
        }
    }
}

/// Make a description from a bundle record: the role's handles are this process's now. `nonblock`, `shut_rd` and `shut_wr` are the record's own bits (used when it has no
/// shared event); `ev` is the shared flags' event, taken if it can be.
#[allow(clippy::too_many_arguments)]
pub(crate) fn from_record(
    ty: Ty,
    role: u8,
    local: Addr,
    peer: Option<Addr>,
    handles: &[u64],
    ev: Option<u64>,
    nonblock: bool,
    shut_rd: bool,
    shut_wr: bool,
    opts: fdbundle::UnixOpts,
) -> Option<UnixRef> {
    // (a description with a record has `R` as the last of the role's handles)
    let (role, handles, record) = if role & fdbundle::UNIX_RECORD != 0 {
        let (r, rest) = handles.split_last()?;
        (role & !fdbundle::UNIX_RECORD, rest, Some(*r))
    } else {
        (role, handles, None)
    };
    let (state, owned): (State, Vec<u64>) = match role {
        role::FRESH => (State::Fresh, Vec::new()),
        role::BOUND => (
            State::Bound {
                addr: local.clone(),
                rd: *handles.first()?,
            },
            alloc::vec![handles[0]],
        ),
        role::LISTENING => (
            State::Listening {
                addr: local.clone(),
                rd: *handles.first()?,
            },
            alloc::vec![handles[0]],
        ),
        role::STREAM => {
            // (the kernel socket belongs to the stream)
            let u = UnixObj::new(Ty::Stream, nonblock, State::Fresh, Vec::new());
            let s = fd::pair_stream(*handles.first()?, nonblock, u.uid);
            if !ev.is_some_and(|e| s.flags.take_event(e, handles)) {
                if let Some(e) = ev {
                    rt::sys::handle_close(e);
                }
                s.flags.set(NONBLOCK, nonblock);
            }
            // (a stream's shut halves are the kernel socket's, SC3: the record's two bits are not read)
            if let Some(r) = record {
                u.rec.store(r, Ordering::SeqCst);
            }
            u.st.lock().state = State::Stream(StreamEnd {
                s,
                local,
                peer: peer.unwrap_or(Addr::Unnamed),
            });
            u.set_opts(&opts);
            u.sync_timeouts();
            return Some(u);
        }
        role::MSG_PAIR => (
            State::Msg(MsgEnd {
                rx: *handles.first()?,
                tx: handles[0],
                pair: peer.is_some() && ty != Ty::Dgram || peer == Some(Addr::Unnamed),
                local: local.clone(),
                peer: peer.clone(),
            }),
            alloc::vec![handles[0]],
        ),
        role::MSG_SPLIT => (
            State::Msg(MsgEnd {
                rx: *handles.first()?,
                tx: *handles.get(1)?,
                pair: false,
                local: local.clone(),
                peer: peer.clone(),
            }),
            alloc::vec![handles[0], handles[1]],
        ),
        role::MSG_RX => (
            State::Msg(MsgEnd {
                rx: *handles.first()?,
                tx: 0,
                pair: false,
                local: local.clone(),
                peer: None,
            }),
            alloc::vec![handles[0]],
        ),
        role::MSG_TX => (
            State::Msg(MsgEnd {
                rx: 0,
                tx: *handles.first()?,
                pair: false,
                local: local.clone(),
                peer: peer.clone(),
            }),
            alloc::vec![handles[0]],
        ),
        role::MSG_NONE => (
            State::Msg(MsgEnd {
                rx: 0,
                tx: 0,
                pair: false,
                local: local.clone(),
                peer: None,
            }),
            Vec::new(),
        ),
        _ => return None,
    };
    let u = UnixObj::new(ty, nonblock, state, owned);
    if !ev.is_some_and(|e| u.flags.take_event(e, handles)) {
        if let Some(e) = ev {
            rt::sys::handle_close(e);
        }
        u.flags.set(NONBLOCK, nonblock);
        u.flags.set(SHUT_RD, shut_rd);
        u.flags.set(SHUT_WR, shut_wr);
    }
    if let Some(r) = record {
        u.rec.store(r, Ordering::SeqCst);
        // (version 0: the first look at a state that can still change asks the record)
    }
    u.set_opts(&opts);
    Some(u)
}

impl State {
    /// A socket with nothing to read from, now or until it is bound.
    fn is_unbound(&self) -> bool {
        match self {
            State::Fresh => true,
            State::Msg(m) => m.rx == 0,
            _ => false,
        }
    }
}

impl UnixObj {
    /// Give a connected stream's own reads and writes the description's timeouts.
    fn sync_timeouts(&self) {
        if let State::Stream(e) = &self.st.lock().state {
            e.s.flags.set_timeouts(
                self.rcv_ms.load(Ordering::Relaxed),
                self.snd_ms.load(Ordering::Relaxed),
            );
        }
    }

    /// The options a started program keeps.
    pub(crate) fn opts(&self) -> fdbundle::UnixOpts {
        fdbundle::UnixOpts {
            rcv_ms: self.rcv_ms.load(Ordering::Relaxed),
            snd_ms: self.snd_ms.load(Ordering::Relaxed),
            rcvbuf: self.rcvbuf.load(Ordering::Relaxed),
            sndbuf: self.sndbuf.load(Ordering::Relaxed),
            reuse: self.reuse.load(Ordering::Relaxed),
            // (resolved now if it was not: the ticket is this process's to use)
            peer_pid: self.cred.lock().pid(),
        }
    }

    fn set_opts(&self, o: &fdbundle::UnixOpts) {
        self.rcv_ms.store(o.rcv_ms, Ordering::Relaxed);
        self.snd_ms.store(o.snd_ms, Ordering::Relaxed);
        self.rcvbuf.store(o.rcvbuf, Ordering::Relaxed);
        self.sndbuf.store(o.sndbuf, Ordering::Relaxed);
        self.reuse.store(o.reuse, Ordering::Relaxed);
        if o.peer_pid != 0 {
            *self.cred.lock() = Cred::Known(o.peer_pid);
        }
    }
}

/// The kernel's moving of bytes between the program's buffers and the library's, for a datagram: a **scratch socket pair** of the description (made at the first datagram, closed with
/// it), so that a buffer that is not the program's memory is `EFAULT` and not a fault of the program, as Linux has it. One `socket_writev` or `socket_readv` moves the segments (the kernel
/// reads the vector once and checks every segment), so a datagram costs two calls here besides the channel's. The pair is the description's: one thread uses it at a time (the lock is held for
/// the two calls, which never wait), another thread's datagram of the same socket takes the next turn; sockets are not slowed by one another.
pub(crate) struct Scratch {
    w: u64,
    r: u64,
}

impl Scratch {
    /// The pair, made if it is not (room for the largest datagram, and a page for each of its segments: bytes written in small pieces hold a page each).
    fn pair(slot: &mut Option<Scratch>) -> Result<(u64, u64), c_int> {
        if let Some(sc) = slot {
            return Ok((sc.w, sc.r));
        }
        let c = rt::sys::socket_create();
        if c.status != 0 {
            return Err(ENOMEM);
        }
        let (w, r) = (c.a1 as u64, c.a2 as u64);
        let room = rt::abi::limits::SOCKET_IO_MAX as u64
            + (rt::abi::socket_vec::IOV_MAX + 1) * rt::abi::limits::SOCKET_PAGE as u64;
        if rt::sys::socket_set_capacity(r, room).status != 0 {
            rt::sys::handle_close(w);
            rt::sys::handle_close(r);
            return Err(ENOMEM);
        }
        *slot = Some(Scratch { w, r });
        Ok((w, r))
    }

    /// Give the pair up (it may hold bytes a failed call left): the next datagram makes another.
    pub(crate) fn discard(slot: &mut Option<Scratch>) {
        if let Some(sc) = slot.take() {
            rt::sys::handle_close(sc.w);
            rt::sys::handle_close(sc.r);
        }
    }
}

/// Copy `src` over the segments `iov` through the description's scratch pair. How many bytes went: the segments' room or `src`, whichever is less.
fn scatter(u: &UnixRef, src: &[u8], iov: &[[u64; 2]]) -> Result<usize, c_int> {
    scatter_via(&u.scratch, src, iov)
}

/// [`scatter`] through the scratch pair in `slot` (a description's own: `UnixObj::scratch`).
pub(crate) fn scatter_via(
    slot: &Mutex<Option<Scratch>>,
    src: &[u8],
    iov: &[[u64; 2]],
) -> Result<usize, c_int> {
    use rt::abi::status::Status;
    let Some(room) = crate::sig::iov_total(iov) else {
        return Err(EINVAL);
    };
    let n = src.len().min(room);
    if n == 0 {
        return Ok(0);
    }
    let mut slot = slot.lock();
    let (w, r) = Scratch::pair(&mut slot)?;
    let wr = rt::sys::socket_write(w, src.as_ptr(), n);
    if wr.status != 0 || wr.a1 != n {
        Scratch::discard(&mut slot);
        return Err(EIO);
    }
    // (only as many segments as the bytes reach: a vector of more than `SOCKET_IO_MAX` in all is TOO_BIG to the kernel)
    let window = match crate::sig::iov_window(iov, 0, n) {
        Ok(w) => w,
        Err(e) => {
            Scratch::discard(&mut slot);
            return Err(e);
        }
    };
    let got = rt::sys::socket_xferv(r, false, &window[..], 0);
    match Status::from_code(got.status) {
        Some(Status::Ok) if got.a1 >= n => Ok(n),
        Some(Status::InvalidArgs) => {
            Scratch::discard(&mut slot);
            Err(EFAULT)
        }
        _ => {
            Scratch::discard(&mut slot);
            Err(EIO)
        }
    }
}

/// The segments `iov` joined into `out` through the description's scratch pair: `EFAULT` for a bad address. `out` is as long as the segments' sum.
fn gather(u: &UnixRef, iov: &[[u64; 2]], out: &mut [u8]) -> Result<(), c_int> {
    gather_via(&u.scratch, iov, out)
}

/// [`gather`] through the scratch pair in `slot`.
pub(crate) fn gather_via(
    slot: &Mutex<Option<Scratch>>,
    iov: &[[u64; 2]],
    out: &mut [u8],
) -> Result<(), c_int> {
    use rt::abi::status::Status;
    if out.is_empty() {
        return Ok(());
    }
    let mut slot = slot.lock();
    let (w, r) = Scratch::pair(&mut slot)?;
    let put = rt::sys::socket_xferv(w, true, iov, 0);
    match Status::from_code(put.status) {
        Some(Status::Ok) if put.a1 == out.len() => {}
        Some(Status::InvalidArgs) => {
            Scratch::discard(&mut slot);
            return Err(EFAULT);
        }
        _ => {
            Scratch::discard(&mut slot);
            return Err(EIO);
        }
    }
    let got = rt::sys::socket_read(r, out.as_mut_ptr(), out.len());
    if got.status == 0 && got.a1 == out.len() {
        Ok(())
    } else {
        Scratch::discard(&mut slot);
        Err(EIO)
    }
}
