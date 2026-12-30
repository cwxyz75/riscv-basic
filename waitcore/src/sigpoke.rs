//! SGN4: the words by which a signal reaches a thread at any moment, without one being lost between a check and a sleep.
//!
//! A sender [`post`]s (the signal, then the thread's **poke** word) and only then interrupts the thread. A thread that looks for signals
//! clears the word first ([`look`]) and sleeps through a stub that reads it again just before the call ([`stub_sleeps`]): a signal sent
//! after the look finds the stub, whatever took the kernel's sticky interrupt in between.
//!
//! A thread that runs the program's own code is stopped at its return to user mode. One stop is asked for at a time ([`claim_stop`]);
//! whoever resolves it lets go of it first ([`release_stop`]) and only then reads the thread ([`at_stop`]), so that a sender that found
//! the stop pending had posted before the read. `tests/sigpoke_loom.rs` checks both.

#[cfg(not(loom))]
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
#[cfg(loom)]
use loom::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// The stop word: no stop is asked for.
pub const IDLE: u32 = 0;
/// A stop has been asked for and not yet resolved.
pub const PENDING: u32 = 1;

/// Mark the signals `bits` for the thread: the set first, then the word its stubs read. The caller then interrupts the thread.
pub fn post(pending: &AtomicU64, poke: &AtomicU32, bits: u64) {
    pending.fetch_or(bits, Ordering::SeqCst);
    // (a swap, as the looks' are: each takes over what the one before it had posted, so a look that reads any of them sees every signal)
    poke.swap(1, Ordering::SeqCst);
}

/// The thread looks: the word is cleared first, then the set is read. What is not in `mask` of it. The clearing is a read-modify-write: it
/// either reads a sender's post, and then sees its signal, or comes before it, and then the word stays set.
pub fn look(poke: &AtomicU32, pending: &AtomicU64, mask: u64) -> u64 {
    poke.swap(0, Ordering::SeqCst);
    pending.load(Ordering::SeqCst) & !mask
}

/// What a blocking stub does at its head: the call is made only if nothing was posted since the look (`libsys`'s `_c` wrappers).
pub fn stub_sleeps(poke: &AtomicU32) -> bool {
    poke.load(Ordering::SeqCst) == 0
}

/// Ask for a stop: false if one is pending already (its resolver sees what the caller posted).
pub fn claim_stop(stop: &AtomicU32) -> bool {
    // (a swap, not a compare: it writes either way, so the resolver's swap reads it and sees what was posted before it)
    stop.swap(PENDING, Ordering::SeqCst) == IDLE
}

/// Let go of the pending stop: true if it was pending (the caller then owns the thread's resume).
pub fn release_stop(stop: &AtomicU32) -> bool {
    stop.swap(IDLE, Ordering::SeqCst) == PENDING
}

/// What to do with a thread stopped for a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolve {
    /// It is inside the C library (or cannot run a handler now): it delivers on its way out.
    Resume,
    /// It runs the program's own code: a handler is set up for it.
    Deliver,
}

/// `depth`: the library entries the thread is inside. `other`: anything else that forbids a handler now (a library lock held, its limit of
/// kept calls).
pub fn at_stop(depth: u32, other: u32) -> Resolve {
    if depth != 0 || other != 0 {
        Resolve::Resume
    } else {
        Resolve::Deliver
    }
}
