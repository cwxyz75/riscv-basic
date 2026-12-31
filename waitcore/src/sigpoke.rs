//! SGN4: the words by which a signal reaches a thread at any moment, without one being lost between a check and a sleep.
//!
//! A sender [`post`]s (the signal, then the thread's **poke** word) and only then interrupts the thread. A thread that looks for signals
//! clears the word first ([`look`]) and sleeps through a stub that reads it again just before the call ([`stub_sleeps`]): a signal sent
//! after the look finds the stub, whatever took the kernel's sticky interrupt in between.
//!
//! A thread that runs the program's own code is stopped at its return to user mode. One stop is asked for at a time ([`claim_stop`]);
//! whoever resolves it lets go of it first and only then reads the thread ([`at_stop`]), so that a sender that found the stop pending had
//! posted before the read.
//!
//! The stop word lives in a record that outlives its thread and is used again for another, and it carries the record's **generation**: a
//! report of a stop, made by a binding that is older than the sender's asking, may be acted on late. The resolver takes only a stop that
//! is armed (the sender's suspend is in force) and whose word is still the one it looked at ([`take_stop`]), so it never takes the stop of
//! the record's next thread on a look at the last one. `tests/sigpoke_loom.rs` checks all of it.

#[cfg(not(loom))]
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
#[cfg(loom)]
use loom::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// A bit of the stop word: a stop is asked for and not yet resolved.
pub const PENDING: u64 = 1;
/// A bit of the stop word: the asker's suspend is in force, so the thread stays stopped once it stops.
pub const ARMED: u64 = 2;
/// The rest of the word is the record's generation, in steps of this.
const GENERATION: u64 = 4;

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

/// A look's clearing of the word, counted in `used` when it takes a post: what [`keeping`] goes by.
pub fn clear(poke: &AtomicU32, used: &AtomicU32) {
    if poke.swap(0, Ordering::SeqCst) != 0 {
        used.fetch_add(1, Ordering::SeqCst);
    }
}

/// Run `f`, which comes between a look and the sleep that follows it and may clear the word itself (a call to a server, which looks for the
/// signals to say it was interrupted): a post it took is said again, so that the sleep does not begin. Whatever was posted: the clearing is
/// what is detected, since what was posted may be blocked, or marked before the look and the word set after it.
pub fn keeping<R>(poke: &AtomicU32, used: &AtomicU32, f: impl FnOnce() -> R) -> R {
    let before = used.load(Ordering::SeqCst);
    let r = f();
    if used.load(Ordering::SeqCst) != before {
        poke.swap(1, Ordering::SeqCst);
    }
    r
}

/// What a blocking stub does at its head: the call is made only if nothing was posted since the look (`libsys`'s `_c` wrappers).
pub fn stub_sleeps(poke: &AtomicU32) -> bool {
    poke.load(Ordering::SeqCst) == 0
}

/// Ask for a stop: false if one is pending already (its resolver sees what the caller posted).
pub fn claim_stop(stop: &AtomicU64) -> bool {
    // (a read-modify-write that writes either way: the resolver's sees it, and with it what was posted before it)
    stop.fetch_or(PENDING, Ordering::SeqCst) & PENDING == 0
}

/// The claimed stop's suspend has been made.
pub fn arm_stop(stop: &AtomicU64) {
    stop.fetch_or(ARMED, Ordering::SeqCst);
}

/// Let go of the pending stop: true if it was pending (the caller then owns the thread's resume). For the holders of what keeps the thread
/// from ending; a resolver that holds nothing uses [`take_stop`].
pub fn release_stop(stop: &AtomicU64) -> bool {
    stop.fetch_and(!(PENDING | ARMED), Ordering::SeqCst) & PENDING != 0
}

/// The word, if a stop of the generation `gen` (as [`generation`] gives it, in `bits` low bits) is armed in it.
pub fn armed_stop(stop: &AtomicU64, gen: u64, bits: u32) -> Option<u64> {
    let word = stop.load(Ordering::SeqCst);
    let same = (generation(word) ^ gen) & ((1 << bits) - 1) == 0;
    (same && word & (PENDING | ARMED) == PENDING | ARMED).then_some(word)
}

/// Let go of the armed stop [`armed_stop`] showed, if the word has not changed since: true if the caller now owns the thread's resume.
pub fn take_stop(stop: &AtomicU64, word: u64) -> bool {
    stop.compare_exchange(
        word,
        word & !(PENDING | ARMED),
        Ordering::SeqCst,
        Ordering::SeqCst,
    )
    .is_ok()
}

/// The generation of the record's word.
pub fn generation(word: u64) -> u64 {
    word / GENERATION
}

/// The record's thread is gone: the next generation, with no stop asked for.
pub fn retire_stop(stop: &AtomicU64) {
    let next = generation(stop.load(Ordering::SeqCst)).wrapping_add(1);
    stop.store(next.wrapping_mul(GENERATION), Ordering::SeqCst);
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
