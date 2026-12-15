//! `eventfd`'s counter and the signals that say what it is (EPL2): the protocol between a counter in memory several processes
//! share and an event that waiters sleep on. Pure; `libc/src/fdkinds.rs` supplies the machine and `tests/evcount_loom.rs` checks it.
//!
//! **Levels.** READABLE stands for `counter > 0`, WRITABLE for `counter < MAX`. Whoever changes the counter then makes the levels
//! match ([`sync`]): it publishes what it reads and **reads again**; a counter that changed its class in between is published again.
//! So the last publish is checked against the counter as it is after it, whichever thread made it, and a stale one does not stay.
//!
//! **Edges** (EPL3). Setting a signal that is up is an assertion an edge-triggered binding hears, so a publication raises a level
//! only if the change [wakes](Wake) that side (as Linux: a write wakes readers and a read writers) or the level was down
//! ([`raises`]). A publisher that leaves a bit alone because it read it up is safe: whoever takes it down reads the counter again.
//!
//! **A writer with no room** cannot sleep on WRITABLE, which only says there is room for 1. It sleeps for the next take: it says it
//! is there ([`Counter::stuck_add`]), tries again, and waits for a **pulse** (an edge of a third signal, watched by a binding made
//! before the try). A taker changes the counter and then looks for stuck writers; a writer says it is stuck and then looks at the
//! counter. Both are sequentially consistent, so one of the two sees the other: no take is missed. Writers never clear the pulse's
//! signal, so two of them do not take it from each other.

/// The largest value of the counter (Linux's `ULLONG_MAX - 1`).
pub const MAX: u64 = u64::MAX - 1;

/// The side a change of the counter wakes: a write its readers, a take its writers; none for a repair of the levels.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wake {
    None,
    Readers,
    Writers,
}

/// What a publication sets: `(READABLE, WRITABLE)`, given the levels wanted, the bits that are up and whom the change wakes.
pub fn raises(want: (bool, bool), up: (bool, bool), wake: Wake) -> (bool, bool) {
    (
        want.0 && (wake == Wake::Readers || !up.0),
        want.1 && (wake == Wake::Writers || !up.1),
    )
}

/// The counter, its stuck writers and its event. Every access is sequentially consistent.
pub trait Counter {
    fn load(&self) -> u64;
    /// Change `old` to `new`; false if the counter was not `old`.
    fn cas(&self, old: u64, new: u64) -> bool;
    /// Make both levels as given: what is false goes down, and what [`raises`] says is set, in one step.
    fn publish(&self, readable: bool, writable: bool, wake: Wake);
    fn stuck_add(&self);
    fn stuck_sub(&self);
    fn stuck(&self) -> u64;
    /// Clear the pulse's signal and raise it again.
    fn pulse(&self);
}

/// The levels a counter of `v` stands for: `(readable, writable)`.
pub fn levels(v: u64) -> (bool, bool) {
    (v > 0, v < MAX)
}

/// Make the event's levels match the counter.
pub fn sync<C: Counter + ?Sized>(c: &C) {
    publish(c, Wake::None);
}

/// [`sync`] after a change that wakes `wake`.
fn publish<C: Counter + ?Sized>(c: &C, wake: Wake) {
    let mut want = levels(c.load());
    loop {
        c.publish(want.0, want.1, wake);
        let now = levels(c.load());
        if now == want {
            return;
        }
        want = now;
    }
}

/// Add `n` (at most [`MAX`]); false, and nothing changes, if it does not fit.
pub fn add<C: Counter + ?Sized>(c: &C, n: u64) -> bool {
    loop {
        let v = c.load();
        let Some(new) = v.checked_add(n).filter(|&new| new <= MAX) else {
            return false;
        };
        if c.cas(v, new) {
            publish(c, Wake::Readers);
            return true;
        }
    }
}

/// Take the whole counter, or 1 of it (`EFD_SEMAPHORE`); `None` if it is 0.
pub fn take<C: Counter + ?Sized>(c: &C, semaphore: bool) -> Option<u64> {
    loop {
        let v = c.load();
        if v == 0 {
            return None;
        }
        let got = if semaphore { 1 } else { v };
        if c.cas(v, v - got) {
            publish(c, Wake::Writers);
            if c.stuck() > 0 {
                c.pulse();
            }
            return Some(got);
        }
    }
}

/// [`add`] that waits for room. `next_pulse` sleeps until a pulse made since its binding, which the caller makes before this call;
/// its error (a signal) ends the wait.
pub fn add_waiting<C: Counter + ?Sized, E>(
    c: &C,
    n: u64,
    mut next_pulse: impl FnMut() -> Result<(), E>,
) -> Result<(), E> {
    c.stuck_add();
    let r = loop {
        if add(c, n) {
            break Ok(());
        }
        if let Err(e) = next_pulse() {
            break Err(e);
        }
    };
    c.stuck_sub();
    r
}
