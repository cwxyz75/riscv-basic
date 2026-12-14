//! `rt::ring` (OD278 D4, SIO1): a ring of fixed-size records in a VMO that two processes (or threads) map, with an event, a futex or a port
//! packet as the doorbell. **Between processes the doorbell is an event** ([`EventBell`], OD380): a ring is a VMO plus a channel, and the
//! side that sleeps has its event and the channel's `PEER_CLOSED` bound to one port. The futex doorbell is for the threads of one process
//! (its futexes are private), and the port packet for two sides that trust each other with their ports. The indices, the flag protocol and the blocking loops are `kcore::ring`, host-tested under loom and shuttle; here are the mapping (the
//! thin unsafe layer) and the two doorbells.
//!
//! The creator makes the VMO with [`Shape::bytes`] bytes (committed, if another job maps it), maps it and calls [`Shape::create`]; each side then
//! maps it and attaches a [`Producer`] or a [`Consumer`] with the shape it expects. Nothing read from the VMO is trusted (`kcore::ring`), but a
//! peer that is given the VMO's handle with `RESIZE` could shrink it and make the other side fault: hand it over without.
//!
//! **The producers of an MPSC ring trust each other.** One takes its slot before it writes it, so one that dies or stops between the two, or that
//! never publishes, stops the ring at that slot: the consumer finds it empty from then on, with nothing to report. Processes that do not trust each
//! other get a ring each.
//!
//! **A ring lends no priority**, and only the channel says that the other process died ([`EventBell::bind`]).

use crate::{sys, Ret};
use abi::status::Status;
use core::sync::atomic::{fence, AtomicU32, Ordering};

pub use kcore::ring::*;

/// A mapped region of shared memory.
#[derive(Clone, Copy)]
pub struct Mapping {
    base: usize,
    bytes: usize,
}

impl Mapping {
    /// # Safety
    /// `base` (a multiple of 4) is the start of `bytes` bytes mapped read-write, for as long as the value or a copy of it is used, and this
    /// process touches them only through such values and atomics or volatile accesses (another process writes them when it pleases).
    pub unsafe fn new(base: usize, bytes: usize) -> Mapping {
        Mapping { base, bytes }
    }

    /// The address of byte `off`, which is inside the region (a panic otherwise: offsets come from the caller's layout, never from the peer).
    pub fn byte(&self, off: usize) -> *mut u8 {
        assert!(off < self.bytes, "outside the ring's region");
        (self.base + off) as *mut u8
    }

    fn word(&self, off: usize) -> &AtomicU32 {
        assert!(off.is_multiple_of(4) && off < self.bytes && self.bytes - off >= 4);
        // SAFETY: `new`'s contract: the word at `base + off` is mapped, aligned, and accessed only atomically.
        unsafe { &*((self.base + off) as *const AtomicU32) }
    }
}

impl Mem for Mapping {
    fn load(&self, off: usize) -> u32 {
        self.word(off).load(Ordering::Acquire)
    }
    fn store(&self, off: usize, v: u32) {
        self.word(off).store(v, Ordering::Release)
    }
    fn fence(&self) {
        fence(Ordering::SeqCst)
    }
}

impl AtomicMem for Mapping {
    fn cas(&self, off: usize, old: u32, new: u32) -> bool {
        self.word(off)
            .compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
    fn add(&self, off: usize, n: u32) {
        self.word(off).fetch_add(n, Ordering::AcqRel);
    }
    fn bytes(&self) -> usize {
        self.bytes
    }
}

fn expired(deadline: u64) -> bool {
    deadline != u64::MAX && sys::clock_ns() >= deadline
}

/// Both doorbells as **private** futexes on the bell words, for the threads of one process (OD380): every side uses the same mapping, a
/// futex's address being its key. Deadlines are nanoseconds on the `clock_ns` clock. A wake needs the mapping writable, which the ring's
/// indices need anyway.
#[derive(Clone, Copy)]
pub struct FutexBell(pub Mapping);

impl Bell for FutexBell {
    type Error = Status;

    fn wake(&self, word: usize) -> Result<(), Status> {
        let addr = self.0.word(word).as_ptr();
        match sys::futex_wake_ext(addr, u32::MAX, 0, 0).status() {
            Some(Status::Ok) => Ok(()),
            s => Err(s.unwrap_or(Status::BadSyscall)),
        }
    }

    fn wait(&self, word: usize, seen: u32, deadline: u64) -> Result<Wait, Status> {
        let addr = self.0.word(word).as_ptr();
        let r = sys::futex_wait_ext_ns(addr, seen, deadline, 0, 0);
        match r.status() {
            // (a peer that keeps waking, or keeps moving the word, must not keep us past the deadline)
            Some(Status::Ok | Status::ShouldWait | Status::Retry) if expired(deadline) => {
                Ok(Wait::TimedOut)
            }
            Some(Status::Ok | Status::ShouldWait | Status::Retry) => Ok(Wait::Woken),
            Some(Status::TimedOut) => Ok(Wait::TimedOut),
            s => Err(s.unwrap_or(Status::BadSyscall)),
        }
    }
}

/// Doorbells as packets (`port_queue`): the peer is woken by a packet with `key` on its port `peer` (a handle with `WRITE`, which is also the
/// right to spend that port's job's queued-data quota: give it only to a peer trusted with that), and this side sleeps on its own port `own`,
/// which is the ring's alone (the wait takes whatever is there). A side with a loop of its own on its port does not call the blocking forms: it
/// takes the packet there and uses [`Consumer::announce`] and [`Consumer::awake`]. A side that only rings, or only sleeps, leaves the other 0.
/// A wake is one packet to one port, so it is not a doorbell for several producers to sleep behind: an MPSC ring's blocking send refuses it.
#[derive(Clone, Copy)]
pub struct PortBell {
    pub peer: u64,
    pub key: u64,
    pub own: u64,
}

impl Bell for PortBell {
    type Error = Status;
    const ONE_SLEEPER: bool = true;

    fn wake(&self, _word: usize) -> Result<(), Status> {
        status(sys::port_queue(self.peer, self.key, [0; 4]))
    }

    fn wait(&self, _word: usize, _seen: u32, deadline: u64) -> Result<Wait, Status> {
        let mut p = [crate::PortPacket::default()];
        let r = sys::port_wait_many_ns(self.own, &mut p, deadline);
        match r.status() {
            // (a peer that floods the port must not keep us past the deadline)
            Some(Status::Ok) if expired(deadline) => Ok(Wait::TimedOut),
            Some(Status::Ok) => Ok(Wait::Woken),
            Some(Status::TimedOut) => Ok(Wait::TimedOut),
            s => Err(s.unwrap_or(Status::BadSyscall)),
        }
    }
}

/// The signal an [`EventBell`] raises on an event.
pub const DOORBELL: u32 = 1 << 24;
/// The keys of an [`EventBell`]'s own port.
const KEY_BELL: u64 = 1;
const KEY_PEER: u64 = 2;

/// The doorbell of a ring between processes (OD380): each side has an event of its own, which the other raises ([`DOORBELL`], a
/// level: a ring before the sleep is not lost). The handles are the caller's; the port is this value's.
pub struct EventBell {
    peer: u64,
    own: u64,
    port: u64,
}

impl EventBell {
    /// The half that only rings `peer`'s event (SIGNAL): a side whose own wake-ups come to a loop's port.
    pub const fn ringer(peer: u64) -> EventBell {
        EventBell {
            peer,
            own: 0,
            port: 0,
        }
    }

    /// Both halves: ring `peer`, and sleep on a new port with `own` (WAIT and SIGNAL) and `channel`'s `PEER_CLOSED` bound, so that
    /// the other process's death ends the sleep with `PeerClosed`.
    pub fn bind(peer: u64, own: u64, channel: u64) -> Result<EventBell, Status> {
        let p = sys::port_create();
        status(p)?;
        let bell = EventBell {
            peer,
            own,
            port: p.a1 as u64,
        };
        status(sys::port_bind(bell.port, own, DOORBELL, KEY_BELL))?;
        status(sys::port_bind(
            bell.port,
            channel,
            abi::signals::PEER_CLOSED,
            KEY_PEER,
        ))?;
        Ok(bell)
    }

    /// Lower this side's own signal: before it looks at the ring again.
    pub fn clear(&self) {
        let _ = sys::event_signal(self.own, DOORBELL, 0);
    }

    /// Sleep until this side's event is raised (it is lowered again before the return) or the peer has gone.
    pub fn sleep(&self, deadline: u64) -> Result<Wait, Status> {
        let mut p = [crate::PortPacket::default()];
        let r = sys::port_wait_many_ns(self.port, &mut p, deadline);
        match r.status() {
            Some(Status::Ok) if p[0].key == KEY_PEER => Err(Status::PeerClosed),
            // (a peer that keeps ringing must not keep us past the deadline)
            Some(Status::Ok) if expired(deadline) => Ok(Wait::TimedOut),
            Some(Status::Ok) => {
                self.clear();
                Ok(Wait::Woken)
            }
            Some(Status::TimedOut) => Ok(Wait::TimedOut),
            s => Err(s.unwrap_or(Status::BadSyscall)),
        }
    }
}

impl Drop for EventBell {
    fn drop(&mut self) {
        if self.port != 0 {
            sys::handle_close(self.port);
        }
    }
}

impl Bell for EventBell {
    type Error = Status;
    // (one event per side: of two sleeping producers, one could lower the signal the other waits for)
    const ONE_SLEEPER: bool = true;

    fn wake(&self, _word: usize) -> Result<(), Status> {
        status(sys::event_signal(self.peer, 0, DOORBELL))
    }

    fn wait(&self, _word: usize, _seen: u32, deadline: u64) -> Result<Wait, Status> {
        self.sleep(deadline)
    }
}

fn status(r: Ret) -> Result<(), Status> {
    match r.status() {
        Some(Status::Ok) => Ok(()),
        s => Err(s.unwrap_or(Status::BadSyscall)),
    }
}
