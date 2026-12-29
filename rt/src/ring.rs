//! `rt::ring` (OD278 D4, SIO1): a ring of fixed-size records in a VMO that two processes (or threads) map, with an event, a futex or a port
//! packet as the doorbell. **Between processes the doorbell is the channel's own signal bit** ([`ChannelBell`], OD380, OD397): a ring is a VMO plus a channel, and the
//! side that sleeps has its end of the channel bound, for the bit and `PEER_CLOSED`, to one port. The futex doorbell is for the threads of one process
//! (its futexes are private), and the port packet for two sides that trust each other with their ports. The indices, the flag protocol and the blocking loops are `kshared::ring`, host-tested under loom and shuttle; here are the mapping (the
//! thin unsafe layer) and the two doorbells.
//!
//! The creator makes the VMO with [`Shape::bytes`] bytes (committed, if another job maps it), maps it and calls [`Shape::create`]; each side then
//! maps it and attaches a [`Producer`] or a [`Consumer`] with the shape it expects. Nothing read from the VMO is trusted (`kshared::ring`), but a
//! peer that is given the VMO's handle with `RESIZE` could shrink it and make the other side fault: hand it over without.
//!
//! **The producers of an MPSC ring trust each other.** One takes its slot before it writes it, so one that dies or stops between the two, or that
//! never publishes, stops the ring at that slot: the consumer finds it empty from then on, with nothing to report. Processes that do not trust each
//! other get a ring each.
//!
//! **A ring lends no priority**, and only the channel says that the other process died ([`ChannelBell::bind`]).

use crate::{sys, Ret};
use abi::status::Status;
use core::sync::atomic::{fence, AtomicU32, Ordering};

pub use kshared::ring::*;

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
            Some(Status::Ok | Status::ShouldWait) if expired(deadline) => Ok(Wait::TimedOut),
            Some(Status::Ok | Status::ShouldWait) => Ok(Wait::Woken),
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

/// The user signal a [`ChannelBell`] raises on the other end of the channel: user bit 0 (bit 24).
pub const DOORBELL: u32 = 1 << 24;

/// The doorbell of a ring between processes (OD380, OD397, SKT9): **the channel's own user bit**. A ring is `object_signal_peer(channel, 0, bit)`,
/// which sets the bit on the other end of the channel and is an edge even when the bit was already up (IPK1); the sleeper binds its own end of
/// the channel to a port of this value's for `bit | PEER_CLOSED` with `EDGE`, so **one binding hears both the ring and the peer's death**, and it
/// never clears the bit: every ring is an edge, and a ring between the bind and the sleep is an edge the sleep sees. The binding is made **before**
/// the flag of `kshared::ring` is raised (cheap, and right even if a bit were ever lowered: the kernel also reports a bit already up once at the bind), and the ring is looked at again after the flag, as always.
/// The channel is the caller's, and so are its other uses: a ring's channel may carry calls, whose signals are not in this bell's mask.
pub struct ChannelBell {
    channel: u64,
    bit: u32,
    port: u64,
    /// The peer has been seen to go: an edge reports it once, and a later sleep must still end.
    closed: core::cell::Cell<bool>,
}

impl ChannelBell {
    /// The half that only rings: the other end's `bit` (a side whose own wake-ups come to a loop's port, which binds `channel` itself, for
    /// `bit` with `EDGE`).
    pub const fn ringer(channel: u64, bit: u32) -> ChannelBell {
        ChannelBell {
            channel,
            bit,
            port: 0,
            closed: core::cell::Cell::new(false),
        }
    }

    /// Both halves: ring `channel`'s other end with `bit`, and sleep on a new port with `channel` bound for `bit | PEER_CLOSED` (EDGE), so that
    /// the other process's death ends the sleep with `PeerClosed`. `bit` is one of the user bits (24 to 31).
    pub fn bind(channel: u64, bit: u32) -> Result<ChannelBell, Status> {
        let p = sys::port_create();
        status(p)?;
        let bell = ChannelBell {
            channel,
            bit,
            port: p.a1 as u64,
            closed: core::cell::Cell::new(false),
        };
        // (a failure drops `bell`, which closes the port)
        status(sys::port_bind_flags(
            bell.port,
            channel,
            bit | abi::signals::PEER_CLOSED,
            KEY_BELL,
            abi::port_flags::EDGE,
        ))?;
        Ok(bell)
    }

    /// Whether this value has a port to sleep on ([`ChannelBell::bind`]), not only to ring ([`ChannelBell::ringer`]).
    pub const fn sleeps(&self) -> bool {
        self.port != 0
    }

    /// Ring this side's **own** end: for a side that comes back to a ring with more in it (an edge for its own binding).
    pub fn ring_self(&self) {
        let _ = sys::object_signal(self.channel, 0, self.bit);
    }

    /// Sleep until the other end rings or goes. A ring that came since the binding was made is not lost; the peer's death is `Err(PeerClosed)`,
    /// again at every later sleep.
    pub fn sleep(&self, deadline: u64) -> Result<Wait, Status> {
        if self.closed.get() {
            return Err(Status::PeerClosed);
        }
        let mut p = [crate::PortPacket::default()];
        let r = sys::port_wait_many_ns(self.port, &mut p, deadline);
        match r.status() {
            Some(Status::Ok) if p[0].observed & abi::signals::PEER_CLOSED != 0 => {
                self.closed.set(true);
                Err(Status::PeerClosed)
            }
            // (a peer that keeps ringing must not keep us past the deadline)
            Some(Status::Ok) if expired(deadline) => Ok(Wait::TimedOut),
            Some(Status::Ok) => Ok(Wait::Woken),
            Some(Status::TimedOut) => Ok(Wait::TimedOut),
            s => Err(s.unwrap_or(Status::BadSyscall)),
        }
    }
}

impl Drop for ChannelBell {
    fn drop(&mut self) {
        if self.port != 0 {
            sys::handle_close(self.port);
        }
    }
}

impl Bell for ChannelBell {
    type Error = Status;
    // (one port, one binding: a wake reaches one sleeper)
    const ONE_SLEEPER: bool = true;

    fn wake(&self, _word: usize) -> Result<(), Status> {
        status(sys::object_signal_peer(self.channel, 0, self.bit))
    }

    fn wait(&self, _word: usize, _seen: u32, deadline: u64) -> Result<Wait, Status> {
        self.sleep(deadline)
    }
}

/// The key of a [`ChannelBell`]'s own port's one binding.
const KEY_BELL: u64 = 1;

fn status(r: Ret) -> Result<(), Status> {
    match r.status() {
        Some(Status::Ok) => Ok(()),
        s => Err(s.unwrap_or(Status::BadSyscall)),
    }
}
