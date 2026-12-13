//! The priority-inheritance futex (L23, SCHED-SMP-SPEC 4.8, "PI futex"): the lock word's protocol and the queue of waiters, as pure logic over a
//! `Word` (the 64-bit word in user memory) and the donation graph (`kcore::donate`: a node and a lock per thread, TTB2).
//!
//! The word: 64 bits, 8-byte aligned (OD289); 0 is free; otherwise bits 0 to 61 hold the owner's thread id, bit 62 `OWNER_DIED`, bit 63 `WAITERS`.
//! User code locks by a compare-and-swap of 0 to its own id and unlocks by a compare-and-swap of its id to 0; either failing enters the kernel,
//! which does the rest here under the key's bucket lock. Every thread id fits (the counter refuses at `sched::MAX_TID`, 2^62 - 1: CNT1).
//!
//! A waiter is queued in effective-priority order (FIFO among equals) and **donates** to the owner; the unlock hands the lock to the head, revokes
//! its donation and retargets the others to it, so the highest-priority waiter always gets the lock (PF2). While a thread is queued the word names
//! a live thread and the graph holds the waiter's edge to it (PF1). A waiter that times out, is killed or interrupted leaves the queue
//! (`cancel`) and is revoked; the last one to leave a futex clears the word's `WAITERS` bit (one compare-and-swap, under the bucket lock that every
//! enqueue also takes, so a waiter that arrives later sets it again: PF1), so the owner's next user-mode unlock succeeds with no call.
//!
//! The kernel owner's death poisons the word (`OWNER_DIED`, owner kept) and wakes every waiter, which reports BAD_STATE (`owner_died_one`, a futex
//! at a time: the owner's donors name the futexes, `donate::first_donor`, so nothing looks in the buckets). The kernel never guesses a recovery.
//!
//! The compare-and-swap loops of `lock` and `unlock` try at most [`SETTLE_TRIES`] times against a word that other harts keep changing, and then
//! answer [`PiError::Unsettled`] (SHOULD_WAIT) before they have changed anything; `poison` gives up after as many.

use crate::chunkvec::ChunkVec;
use crate::donate::{self, Change, Graph, Kind};
use crate::fmap::FMap;
use crate::sched::Tid;

/// Where the priority changes of an operation go as it makes them (the kernel applies each to the run queues once the changed thread's lock is let go): nothing
/// is collected.
pub type Sink<'a> = &'a mut dyn FnMut(Change);

/// The owner's thread id (bits 0 to 61).
pub const OWNER_MASK: u64 = (1 << 62) - 1;
pub const OWNER_DIED: u64 = 1 << 62;
pub const WAITERS: u64 = 1 << 63;
pub use crate::sched::MAX_TID;
const _: () = assert!(MAX_TID == OWNER_MASK, "every thread id fits the owner bits");

/// How many times `lock`, `unlock` and `poison` look at a word that changed under them before they stop trying.
pub const SETTLE_TRIES: usize = 16;

/// A PI futex: a private one (a process and an address in its address space) or a shared one (a VMO and an offset): the same key as the plain futexes
/// (OF4).
pub type Key = crate::futex::Key;

/// The 64-bit lock word in user memory, as the kernel reaches it (a physical address with one atomic load and compare-and-swap).
pub trait Word {
    fn load(&self) -> u64;
    /// Replace `old` by `new`; the current value on failure.
    fn cas(&self, old: u64, new: u64) -> Result<u64, u64>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PiError {
    /// The caller owns it already, the owner has died or is not a live thread of the process, or the wait would close a cycle or a chain
    /// too long: BAD_STATE. Nothing was queued.
    BadState,
    /// `unlock` by a thread that is not the owner: ACCESS_DENIED.
    NotOwner,
    /// `lock` could not reserve the room it needs to queue the caller: NO_MEMORY, nothing changed (the word included). Everything after a
    /// successful reservation (hand-over, cancel, death) allocates nothing (T248).
    NoMemory,
    /// The word changed under the call `SETTLE_TRIES` times in a row (another hart kept storing to it): SHOULD_WAIT, try again. Nothing was queued or
    /// handed over.
    Unsettled,
}

/// What `lock` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Lock {
    /// The caller owns the lock.
    Acquired,
    /// A poll (`wait` false) found the lock held: nothing was queued and nothing donated.
    WouldBlock,
    /// The caller is queued and donating to the owner: block until the lock is handed over, a kill, an interrupt or the deadline. The effective
    /// priorities the donation moved went to the sink.
    Blocked,
    /// The word names an owner the caller did not prepare for (`live` answered `Owner::Recheck`: a shared futex's lock holds the address space of the
    /// owner it read before its locks, and a process rewrote the word since, T335 slice D). Nothing was changed: the caller starts again with this owner.
    Recheck(Tid),
}

/// What the caller of `lock` knows of the thread a lock word names (`live`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// A live thread that may own the lock: it is waited for (and lent a priority).
    Live,
    /// Not a live thread that may own it: the lock is poisoned (`OWNER_DIED`) and the call answers BAD_STATE.
    Gone,
    /// The caller cannot tell (it does not hold what it needs to ask: a shared futex's owner in a process whose address space it did not lock): `lock`
    /// answers `Lock::Recheck` and changes nothing.
    Recheck,
}

impl From<bool> for Owner {
    fn from(live: bool) -> Owner {
        if live {
            Owner::Live
        } else {
            Owner::Gone
        }
    }
}

/// What `unlock` did.
#[derive(Debug, PartialEq, Eq)]
pub enum Unlock {
    /// Nobody waited: the word is 0.
    Free,
    /// The lock went to `to`, who is to be woken; the effective priorities the hand-over moved went to the sink.
    Handed { to: Tid },
}

/// How a queued thread's wait ended, when it did not give up: left for the woken thread to take (`take_outcome`), so it never reads the word again
/// (its page may be gone by then).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The lock was handed to it: it owns the futex.
    Granted,
    /// The owner died (or the process ended) with it queued: BAD_STATE.
    Died,
}

#[derive(Debug)]
struct Rec {
    owner: Tid,
    /// The queued waiters, best first.
    /// (in blocks of the stated order: a futex every thread waits on is a long queue, OD227 point 7)
    waiters: ChunkVec<Tid>,
}

/// A thread that queued: where, and how its wait ended if the owner ended it (a hand-over or a death: left for the woken thread to take, so
/// that it never reads the word again). The entry stays until the thread takes the outcome or cancels, so the one reservation `lock` made for it
/// pays for everything after.
#[derive(Debug)]
struct Waiting {
    key: Key,
    outcome: Option<Outcome>,
}

/// The PI futexes of one bucket (the kernel keeps one per futex bucket, under the bucket's lock).
///
/// Allocation (T248): only `lock` allocates, in one reservation at the point where it decides to queue (`NoMemory`, nothing changed). A queued
/// thread has one `Waiting`, is in one record's queue, and a record exists only while somebody is queued, so every table is bounded by the
/// number of waiters and the reservation made for the newest waiter covers hand-over, cancel, the owner's death and the end of the process.
#[derive(Debug, Default)]
pub struct PiFutexes {
    recs: FMap<Key, Rec>,
    waiting: FMap<Tid, Waiting>,
    /// Waiters a call ended without being asked to (a record the user's own stores made stale): the caller wakes them (`drain_wake`). Its
    /// capacity is at least the number of entries in `waiting`, kept by `lock`.
    to_wake: ChunkVec<Tid>,
}

impl PiFutexes {
    pub const fn new() -> PiFutexes {
        PiFutexes {
            recs: FMap::new(),
            waiting: FMap::new(),
            to_wake: ChunkVec::new(),
        }
    }

    /// The waiters that a call ended on its own, handed to `f` (nothing allocated; the room stays).
    pub fn drain_wake_into(&mut self, mut f: impl FnMut(&[Tid])) {
        if !self.to_wake.is_empty() {
            for part in self.to_wake.slices() {
                f(part);
            }
            self.to_wake.clear();
        }
    }

    /// Make room for one more queued thread (the reservation `lock` takes at the point of no return): the tables, the record's queue (a spare
    /// queue for a record that is to be made, which `lock` takes if it needs it), the wake list. Nothing is changed by a failure.
    fn reserve_waiter(&mut self, key: Key, owner: Tid) -> Result<ChunkVec<Tid>, PiError> {
        self.recs.reserve(1).map_err(|_| PiError::NoMemory)?;
        self.waiting.reserve(1).map_err(|_| PiError::NoMemory)?;
        let want = self.waiting.len().saturating_add(1);
        if self.to_wake.capacity() < want {
            self.to_wake
                .try_reserve(want.saturating_sub(self.to_wake.len()))
                .map_err(|_| PiError::NoMemory)?;
        }
        let mut spare = ChunkVec::new();
        match self.recs.get_mut(&key) {
            Some(rec) if rec.owner == owner => {
                rec.waiters.try_reserve(1).map_err(|_| PiError::NoMemory)?;
            }
            // (no record, or a stale one that `lock` dissolves first: a new one is made)
            _ => spare.try_reserve(1).map_err(|_| PiError::NoMemory)?,
        }
        Ok(spare)
    }

    /// The record of `key` no longer matches the word (user code stored to it outside the protocol: a plain store, a fast-path lock after an
    /// unlock that was not ours): its waiters are ended with `Died`, their donations revoked, and the record dissolved. Nothing is allocated: the
    /// waiters stay in `waiting` with their outcome, and `to_wake` has room for all of them.
    fn dissolve<G: Graph>(&mut self, g: &G, key: Key, sink: Sink<'_>) {
        let Some(rec) = self.recs.remove(&key) else {
            return;
        };
        let mut waiters = rec.waiters;
        for t in waiters.drain_all() {
            if let Some(w) = self.waiting.get_mut(&t) {
                w.outcome = Some(Outcome::Died);
            }
            self.to_wake.push(t);
            donate::revoke(g, t, sink);
        }
    }

    /// `futex_lock_pi` for thread `me` on `key`. `live(t)` says whether `t` is a live thread of the caller's process. Needs `me` registered in
    /// `d`. With `wait` false a lock that is held is not waited for (`WouldBlock`, nothing queued). On `Blocked` the caller sleeps and then asks
    /// `still_waiting`/`cancel`; the priority changes of a `Blocked` and of a stale record's dissolution go to `sink` (and `drain_wake` names the
    /// waiters that were ended). `NoMemory` is reported before the word or anything else is changed.
    #[allow(clippy::too_many_arguments)] // the word, the graph, the key, the caller, its process's threads, whether to wait, and where the changes go
    pub fn lock<W: Word, L, G: Graph>(
        &mut self,
        d: &G,
        w: &W,
        key: impl Into<Key>,
        me: Tid,
        live: impl Fn(Tid) -> L,
        wait: bool,
        sink: Sink<'_>,
    ) -> Result<Lock, PiError>
    where
        L: Into<Owner>,
    {
        let key = key.into();
        debug_assert!(me != 0 && me <= MAX_TID, "a thread id fits the lock word");
        let mut tries = 0usize;
        loop {
            // (the bound is checked here, before anything is changed: a pass that went round has queued and handed over nothing)
            if tries >= SETTLE_TRIES {
                return Err(PiError::Unsettled);
            }
            tries = tries.saturating_add(1);
            let v = w.load();
            if v == 0 {
                if w.cas(0, me).is_ok() {
                    return Ok(Lock::Acquired);
                }
                continue;
            }
            if v & OWNER_DIED != 0 {
                return Err(PiError::BadState);
            }
            let owner = v & OWNER_MASK;
            if owner == me {
                return Err(PiError::BadState); // a relock would wait for itself
            }
            match live(owner).into() {
                Owner::Live => {}
                Owner::Gone => {
                    // the owner is gone and no one handed the lock over: poison it, as an owner that died with waiters would have
                    let _ = w.cas(v, (v | OWNER_DIED) & !WAITERS);
                    return Err(PiError::BadState);
                }
                // (an owner the caller cannot ask about: nothing is changed, the caller starts again with it)
                Owner::Recheck => return Ok(Lock::Recheck(owner)),
            }
            if !wait {
                return Ok(Lock::WouldBlock);
            }
            // the room the queueing needs, before the word or anything is changed (the one reportable step: after it nothing here allocates)
            let spare = self.reserve_waiter(key, owner)?;
            if v & WAITERS == 0 && w.cas(v, v | WAITERS).is_err() {
                continue; // the word changed: look again
            }
            // (the word names another owner than the record does: user code stored to it outside the protocol; the old waiters are ended)
            let r = self.block_on(d, key, me, owner, spare, sink);
            if r.is_err() {
                self.refused(w, key, owner, matches!(live(owner).into(), Owner::Gone));
            }
            return r;
        }
    }

    /// A refused edge, after `WAITERS` was set: nobody is queued for it. An owner that is `gone` by now ended between the look and the edge (on
    /// another hart, with no lock between them): the word is poisoned, as the look would have done. A frame of its own (KT13).
    #[inline(never)]
    fn refused<W: Word>(&self, w: &W, key: Key, owner: Tid, gone: bool) {
        self.clear_waiters(w, key);
        if gone {
            let v = w.load();
            if v & OWNER_MASK == owner && v & OWNER_DIED == 0 {
                let _ = w.cas(v, (v | OWNER_DIED) & !WAITERS);
            }
        }
    }

    /// The word of `key` loses its `WAITERS` bit when no waiter is queued for it (one compare-and-swap: a failure means somebody else moved the word, and
    /// a poisoned word keeps the state it has). The caller holds the key's bucket lock, which every enqueue takes too.
    fn clear_waiters<W: Word>(&self, w: &W, key: Key) {
        if self.recs.get(&key).is_some() {
            return;
        }
        let v = w.load();
        if v & WAITERS != 0 && v & OWNER_DIED == 0 {
            let _ = w.cas(v, v & !WAITERS);
        }
    }

    /// `lock`'s wait: `me` joins the queue of `key` (owned by `owner`; `spare` is the queue made for it if it is the first) and lends its
    /// priority to the owner (a frame of its own: KT13).
    fn block_on<G: Graph>(
        &mut self,
        d: &G,
        key: Key,
        me: Tid,
        owner: Tid,
        spare: ChunkVec<Tid>,
        sink: Sink<'_>,
    ) -> Result<Lock, PiError> {
        self.enqueue_waiter(d, key, me, owner, spare, sink);
        match donate::donate(d, (me, owner), Kind::Pi(key), sink) {
            Ok(()) => Ok(Lock::Blocked),
            // (a cycle or a chain too long, a thread the graph does not know or that is leaving, or one already lending: the waiter leaves the queue)
            Err(_) => {
                self.leave_queue(me);
                Err(PiError::BadState)
            }
        }
    }

    /// `block_on`'s queueing of `me` on `key`.
    fn enqueue_waiter<G: Graph>(
        &mut self,
        d: &G,
        key: Key,
        me: Tid,
        owner: Tid,
        mut spare: ChunkVec<Tid>,
        sink: Sink<'_>,
    ) {
        if self.recs.get(&key).is_some_and(|r| r.owner != owner) {
            self.dissolve(d, key, sink);
        }
        // queued in arrival order: the unlock picks the best effective priority at that time, first come among equals
        match self.recs.get_mut(&key) {
            Some(rec) => rec.waiters.push(me),
            None => {
                spare.push(me);
                self.recs.insert_reserved(
                    key,
                    Rec {
                        owner,
                        waiters: spare,
                    },
                );
            }
        }
        self.waiting
            .insert_reserved(me, Waiting { key, outcome: None });
    }

    /// `futex_unlock_pi` by `me`: the lock goes to the head of the queue, or the word becomes 0. Allocates nothing; the changes go to `sink`.
    pub fn unlock<W: Word, G: Graph>(
        &mut self,
        d: &G,
        w: &W,
        key: impl Into<Key>,
        me: Tid,
        sink: Sink<'_>,
    ) -> Result<Unlock, PiError> {
        let key = key.into();
        debug_assert!(me != 0 && me <= MAX_TID, "a thread id fits the lock word");
        let mut tries = 0usize;
        loop {
            if tries >= SETTLE_TRIES {
                return Err(PiError::Unsettled);
            }
            tries = tries.saturating_add(1);
            let v = w.load();
            if v & OWNER_DIED != 0 || v & OWNER_MASK != me {
                return Err(PiError::NotOwner);
            }
            // (a record of another owner than the word's: user stores made it stale; its waiters are ended, and this unlock frees the word)
            if self.recs.get(&key).is_some_and(|r| r.owner != me) {
                self.dissolve(d, key, sink);
            }
            let Some(rec) = self.recs.get_mut(&key).filter(|r| !r.waiters.is_empty()) else {
                // nobody queued (a `WAITERS` bit left by a waiter that gave up): free
                if w.cas(v, 0).is_err() {
                    continue;
                }
                self.recs.remove(&key);
                return Ok(Unlock::Free);
            };
            let Some((at, first)) = best_waiter(d, &rec.waiters) else {
                continue; // (filtered above: the queue is not empty)
            };
            let more = rec.waiters.len() > 1;
            let new = first | if more { WAITERS } else { 0 };
            if w.cas(v, new).is_err() {
                continue; // a waiter set `WAITERS` meanwhile: again
            }
            self.hand_off(d, key, (me, at, first), more, sink);
            return Ok(Unlock::Handed { to: first });
        }
    }

    /// `unlock`'s hand-off of `key` by `old` to `first` (at `at` in its queue; `more`: others still wait): it is granted, its donation goes, and every
    /// other waiter's donation moves to it, in one step (each waiter's edge ends and is made again: linear in the waiters; a frame of its own: KT13).
    fn hand_off<G: Graph>(
        &mut self,
        d: &G,
        key: Key,
        (old, at, first): (Tid, usize, Tid),
        more: bool,
        sink: Sink<'_>,
    ) {
        let Some(rec) = self.recs.get_mut(&key) else {
            return;
        };
        rec.waiters.remove(at);
        if let Some(wt) = self.waiting.get_mut(&first) {
            wt.outcome = Some(Outcome::Granted);
        }
        donate::revoke(d, first, sink);
        // (each waiter's lend moves from the old owner to the new one: its edge ends and is made again, the key with it; a waiter that does not lend to the old
        // owner is left as it is. The new owner lends to nobody, but the new edge can still be refused: between the end of the old edge and the making of the new
        // one a maker below the waiter may have made a chain that is now too long, or the waiter is leaving. Such a waiter has no donation to the owner, which PF1
        // does not allow of a queued waiter, so it leaves the queue and is woken with `Died` (BAD_STATE), as a waiter whose edge is refused at its lock is)
        let mut i = 0;
        while let Some(t) = rec.waiters.get(i).copied() {
            if t == first {
                i = i.saturating_add(1);
                continue;
            }
            let ended =
                donate::revoke_edge(d, t, |o| o.to == old && matches!(o.kind, Kind::Pi(_)), sink);
            if let Some(out) = ended {
                if donate::donate(d, (t, first), out.kind, sink).is_err() {
                    rec.waiters.remove(i);
                    if let Some(w) = self.waiting.get_mut(&t) {
                        w.outcome = Some(Outcome::Died);
                    }
                    self.to_wake.push(t);
                    continue;
                }
            }
            i = i.saturating_add(1);
        }
        if more {
            rec.owner = first;
        } else {
            self.recs.remove(&key);
        }
    }

    /// How the wait of `who` ended, if the owner ended it (and forget that).
    pub fn take_outcome(&mut self, who: Tid) -> Option<Outcome> {
        self.waiting.get(&who)?.outcome?;
        self.waiting.remove(&who)?.outcome
    }

    /// Is `who` still queued (not handed the lock, not woken by its owner's death)?
    pub fn still_waiting(&self, who: Tid) -> bool {
        self.waiting.get(&who).is_some_and(|w| w.outcome.is_none())
    }

    /// `who`, queued, gives up (a timeout, a kill, an interrupt): it leaves the queue and its donation is revoked (the priorities that moved go to
    /// `sink`); nothing if it was not queued (it was handed the lock or woken meanwhile). The last waiter to leave a futex clears the word's `WAITERS`
    /// bit with one compare-and-swap (T216 (1)): `word` is the word the caller found for the key, translated only (nothing committed), under the
    /// caller's address-space lock; `None` when it could not (the process is gone, the page is not there): the bit stays and the owner's next unlock
    /// falls to the kernel once, which finds no queue and writes 0.
    pub fn cancel<W: Word, G: Graph>(&mut self, d: &G, who: Tid, word: Option<&W>, sink: Sink<'_>) {
        if !self.still_waiting(who) {
            return;
        }
        let Some(key) = self.waiting.get(&who).map(|w| w.key) else {
            return;
        };
        if self.leave_queue(who) {
            donate::revoke(d, who, sink);
            if let Some(w) = word {
                self.clear_waiters(w, key);
            }
        }
    }

    /// The key `who` is queued on, if it is queued and has not been given an outcome (the give-up path finds its word by it).
    pub fn queued_key(&self, who: Tid) -> Option<Key> {
        self.waiting
            .get(&who)
            .filter(|w| w.outcome.is_none())
            .map(|w| w.key)
    }

    /// Thread `dead` has gone: the record of `key` (which it owns) ends. `donor` is the waiter of it that named the key (`donate::first_donor`). `word` is
    /// the word's value now (`None` if its page is gone). The waiters end with `Died`, their donations are revoked (to `sink`) and they are in
    /// `drain_wake`. Returns whether the word is to be poisoned (`OWNER_DIED`: the word still names the dead thread or is gone); a word that names
    /// someone else is left alone (the record is dissolved). A `donor` still lending to `dead` afterwards (it left the queue meanwhile, or the record
    /// was not the dead thread's: PF1 says neither happens with the donor's edge in place) is revoked, so the loop that asks for the next donor ends.
    /// Allocates nothing.
    pub fn owner_died_one<G: Graph>(
        &mut self,
        d: &G,
        (dead, donor): (Tid, Tid),
        key: impl Into<Key>,
        word: Option<u64>,
        sink: Sink<'_>,
    ) -> bool {
        let key = key.into();
        let poison = self.end_record_of(d, dead, key, word, sink);
        // (a donor whose edge does not name this key is left to its own record: it is not this futex's waiter)
        donate::revoke_edge(d, donor, |o| o.to == dead && o.kind == Kind::Pi(key), sink);
        poison
    }

    /// `owner_died_one`'s end of the record.
    fn end_record_of<G: Graph>(
        &mut self,
        d: &G,
        dead: Tid,
        key: Key,
        word: Option<u64>,
        sink: Sink<'_>,
    ) -> bool {
        if self.recs.get(&key).is_none_or(|r| r.owner != dead) {
            return false;
        }
        if word.is_some_and(|v| v & OWNER_MASK != dead) {
            self.dissolve(d, key, sink);
            return false;
        }
        let Some(rec) = self.recs.remove(&key) else {
            return false;
        };
        let mut waiters = rec.waiters;
        for t in waiters.drain_all() {
            if let Some(w) = self.waiting.get_mut(&t) {
                w.outcome = Some(Outcome::Died);
            }
            self.to_wake.push(t);
            donate::revoke(d, t, sink);
        }
        true
    }

    /// Mark the word of a futex whose owner `dead` has gone: `OWNER_DIED`, owner kept, no `WAITERS`. Only a word that still names `dead` and is not
    /// marked is written: the owner's end read the word before it took the record's bucket lock and marks it after letting that go (OLF2: no lock holds a
    /// locker out meanwhile), and a locker that found `dead` gone may have poisoned the word itself and a thread have taken it over in user mode since.
    /// A word that other harts keep changing is given up on after `SETTLE_TRIES` looks (its waiters have ended with `Died` already, and the next
    /// `lock` finds the owner gone and poisons it: the kernel's `Owner::Gone`).
    pub fn poison<W: Word>(w: &W, dead: Tid) {
        for _ in 0..SETTLE_TRIES {
            let v = w.load();
            if v & OWNER_MASK != dead || v & OWNER_DIED != 0 {
                return;
            }
            if w.cas(v, (v | OWNER_DIED) & !WAITERS).is_ok() {
                return;
            }
        }
    }

    /// How many threads are queued (a leak counter for tests).
    pub fn len(&self) -> usize {
        self.waiting
            .values()
            .filter(|w| w.outcome.is_none())
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty() && self.recs.is_empty()
    }

    /// The structure's own consistency (PF1 and the indexes), for the model tests: every queued thread is in `waiting` and in one record, no
    /// record is empty, every waiting entry without an outcome is in its record's queue, and the room `lock` keeps is there.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
    pub fn audit<G: Graph>(&self, d: &G) -> Result<(), alloc::string::String> {
        use alloc::format;
        let mut seen: usize = 0;
        for (key, rec) in self.recs.iter() {
            if rec.waiters.is_empty() {
                return Err(format!("record {key:?} has no waiters"));
            }
            for &t in &rec.waiters {
                seen = seen.saturating_add(1);
                match self.waiting.get(&t) {
                    Some(w) if w.key == *key && w.outcome.is_none() => {}
                    _ => return Err(format!("waiter {t} of {key:?} not in the index")),
                }
                if donate::target(d, t) != Some(rec.owner) {
                    return Err(format!(
                        "PF1: waiter {t} of {key:?} does not donate to owner {}",
                        rec.owner
                    ));
                }
            }
        }
        if seen != self.len() {
            return Err(format!("{} queued, {} indexed", seen, self.len()));
        }
        if self.to_wake.capacity() < self.waiting.len() {
            return Err(format!(
                "the wake list has room for {}, {} are queued",
                self.to_wake.capacity(),
                self.waiting.len()
            ));
        }
        Ok(())
    }

    /// Take `who` out of its queue and forget it. True if it was queued.
    fn leave_queue(&mut self, who: Tid) -> bool {
        let Some(w) = self.waiting.remove(&who) else {
            return false;
        };
        if let Some(rec) = self.recs.get_mut(&w.key) {
            rec.waiters.retain(|&t| t != who);
            if rec.waiters.is_empty() {
                self.recs.remove(&w.key);
            }
        }
        true
    }
}

/// The waiter with the best effective priority now (donations that reached a waiter while it was queued count), first come among equals,
/// and its place in the queue (a frame of its own, KT13: the queue's iterator, held by value, counted against `unlock`'s bound).
fn best_waiter<G: Graph>(d: &G, waiters: &ChunkVec<Tid>) -> Option<(usize, Tid)> {
    let mut best: Option<(usize, Tid, u8)> = None;
    for (i, &t) in waiters.iter().enumerate() {
        let e = donate::eff(d, t).unwrap_or(0);
        if best.is_none_or(|(_, _, be)| e > be) {
            best = Some((i, t, e));
        }
    }
    best.map(|(i, t, _)| (i, t))
}
