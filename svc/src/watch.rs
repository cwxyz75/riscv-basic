//! The ask to hear a held reply delivered, without allocating when the delivery comes (the heap may be refusing then).
//!
//! A server keeps one place for each listener it serves (`reserve_slot`, made when the listener is, and refused like any other row of it):
//! two entries of room, because a listener can have an ask pending and an answer not yet taken at once. An ask (`ask`) then finds room
//! for its answer always, for a listener that reserved; the delivery (`delivered`) and the taking (`pop`) allocate nothing. Room is given
//! back only when nothing is waiting, so an answer for a listener that has closed since still has its place until it is taken.
//!
//! The two entries rest on this: a connection's held reply is delivered at most once between two takings of the answers (the server takes
//! them at the start of each pass, and a delivery happens once for each port packet of the connection and once in the retry after the pass),
//! so a listener has at most one answer waiting and one ask pending.

use alloc::vec::Vec;

#[derive(Default)]
pub struct DeliveryWatch {
    done: Vec<u64>,
    pending: usize,
    slots: usize,
}

impl DeliveryWatch {
    pub fn new() -> DeliveryWatch {
        DeliveryWatch::default()
    }

    /// Keep room for one more listener's asks. `false`: the heap has none.
    pub fn reserve_slot(&mut self) -> bool {
        // (the answers of listeners that have closed still wait for their taking: they keep their places, and the new listener gets its own)
        let want = 2 * (self.slots + 1) + self.done.len();
        if self.done.capacity() < want && self.done.try_reserve(want - self.done.len()).is_err() {
            return false;
        }
        self.slots += 1;
        true
    }

    /// A listener that reserved is gone.
    pub fn release_slot(&mut self) {
        self.slots = self.slots.saturating_sub(1);
    }

    /// Make an ask: `false` if its answer would have no room (only for a connection that kept no place).
    pub fn ask(&mut self) -> bool {
        if self.done.len() + self.pending < self.done.capacity() {
            self.pending += 1;
            true
        } else {
            false
        }
    }

    /// The connection ended with its ask pending.
    pub fn cancel(&mut self) {
        self.pending = self.pending.saturating_sub(1);
    }

    /// The reply held for `key` reached its client. Allocates nothing.
    pub fn delivered(&mut self, key: u64) {
        self.pending = self.pending.saturating_sub(1);
        debug_assert!(self.done.len() < self.done.capacity());
        self.done.push(key);
    }

    pub fn has_done(&self) -> bool {
        !self.done.is_empty()
    }

    /// One answer, if there is one. When none is left and no ask is pending the room above the listeners' places goes back.
    pub fn pop(&mut self) -> Option<u64> {
        let k = self.done.pop();
        if k.is_none() && self.pending == 0 && self.done.capacity() > 4 * self.slots.max(1) {
            // (nothing waits: a smaller vector in place of this one, made where a refusal leaves the room as it was, never a realloc that
            // aborts when the heap refuses)
            let mut v = Vec::new();
            if v.try_reserve_exact(2 * self.slots).is_ok() {
                self.done = v;
            }
        }
        k
    }

    pub fn capacity(&self) -> usize {
        self.done.capacity()
    }
}
