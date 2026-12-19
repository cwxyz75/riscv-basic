//! A thread's parked calls (CALL3, OD421): the fixed array of four that a thread keeps in its own record for the `channel_call`s it left to be resumed.
//!
//! A `channel_call` interrupted after its server began to read the request (or whose reply failed to copy out) is **parked**: it stays in its end's `calls`, with its
//! reply when one comes, and the thread remembers it here by the end and the call's id. A thread keeps at most [`PARKED_MAX`]; a fifth park pushes the oldest
//! out (the caller ends that call: `ipc::call_end`), so the set allocates nothing and never grows. It is touched only by its own thread (a park, a resume) and
//! by its exit (every entry is ended), so it needs the thread's own lock and no other; an entry names a call by the end's identity (generation included), so a
//! call whose end or record is gone is found missing, never mistaken for another.

use crate::object::ObjId;

/// The most calls a thread keeps parked.
pub const PARKED_MAX: usize = 4;

/// A parked call: the caller's end that holds its record, and the record's id there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParkedRef {
    pub end: ObjId,
    pub id: u64,
}

/// The fixed array of a thread's parked calls, oldest first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParkedSet {
    slots: [Option<ParkedRef>; PARKED_MAX],
}

impl ParkedSet {
    /// No call parked.
    pub const fn new() -> ParkedSet {
        ParkedSet {
            slots: [None; PARKED_MAX],
        }
    }

    /// How many calls are parked.
    pub fn len(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.iter().all(Option::is_none)
    }

    /// Park `call` as the newest. When the set is full the **oldest** goes out of it and is returned: the caller ends that call (its record is removed, its reply, if
    /// any, freed with its handles closed; a late reply to it is CALLER_GONE).
    #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: PARKED_MAX is 4, so every index is in range
    pub fn push(&mut self, call: ParkedRef) -> Option<ParkedRef> {
        let evicted = if self.slots[PARKED_MAX - 1].is_some() {
            self.slots[0]
        } else {
            None
        };
        if evicted.is_some() {
            self.slots.copy_within(1.., 0);
            self.slots[PARKED_MAX - 1] = Some(call);
        } else {
            if let Some(slot) = self.slots.iter_mut().find(|s| s.is_none()) {
                *slot = Some(call);
            }
        }
        evicted
    }

    /// The call `id` of `end` is not parked any more (resumed, or ended by another way): out of the set, the others in order. Whether it was there.
    #[allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)] // INVARIANT: `at` is below PARKED_MAX, so `at + 1` is at most PARKED_MAX
    pub fn take(&mut self, end: ObjId, id: u64) -> bool {
        let Some(at) = self
            .slots
            .iter()
            .position(|s| s.is_some_and(|r| r.end == end && r.id == id))
        else {
            return false;
        };
        self.slots.copy_within(at + 1.., at);
        self.slots[PARKED_MAX - 1] = None;
        true
    }

    /// Whether the call is in the set.
    pub fn contains(&self, end: ObjId, id: u64) -> bool {
        self.slots
            .iter()
            .any(|s| s.is_some_and(|r| r.end == end && r.id == id))
    }

    /// Every parked call, oldest first, and the set emptied: what a thread's exit ends.
    pub fn drain(&mut self) -> impl Iterator<Item = ParkedRef> {
        core::mem::take(&mut self.slots).into_iter().flatten()
    }
}
