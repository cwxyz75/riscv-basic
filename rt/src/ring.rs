//! `rt::ring` (OD278 D4, SIO1): a ring of fixed-size records in a VMO that two processes (or threads) map, with a futex or a port packet as the
//! doorbell. The indices, the flag protocol and the blocking loops are `kcore::ring`, host-tested under loom and shuttle; here are the mapping (the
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
//! **A futex does not say that the other process died.** A side that must notice its peer's death sleeps on a port that also has the peer's channel
//! bound ([`PortBell`], or [`Consumer::announce`] and the side's own events), or waits with a deadline its caller asked for.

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

/// Both doorbells as SHARED futexes on the bell words (OF4). Deadlines are nanoseconds on the `clock_ns` clock. A wake needs the mapping
/// writable, which the ring's indices need anyway.
#[derive(Clone, Copy)]
pub struct FutexBell(pub Mapping);

impl Bell for FutexBell {
    type Error = Status;

    fn wake(&self, word: usize) -> Result<(), Status> {
        let addr = self.0.word(word).as_ptr();
        match sys::futex_wake_ext(addr, u32::MAX, abi::futex_flags::SHARED, 0).status() {
            Some(Status::Ok) => Ok(()),
            s => Err(s.unwrap_or(Status::BadSyscall)),
        }
    }

    fn wait(&self, word: usize, seen: u32, deadline: u64) -> Result<Wait, Status> {
        let addr = self.0.word(word).as_ptr();
        let r = sys::futex_wait_ext_ns(addr, seen, deadline, abi::futex_flags::SHARED, 0);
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

fn status(r: Ret) -> Result<(), Status> {
    match r.status() {
        Some(Status::Ok) => Ok(()),
        s => Err(s.unwrap_or(Status::BadSyscall)),
    }
}
