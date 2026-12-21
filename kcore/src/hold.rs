//! A hold: one thread at a time has it, the others wait in order and lend their priority to the one that has it (STR1, OD394; KERNEL-V1-SPEC amendment of 2026-12-20).
//!
//! Two holds of this shape exist: **a file VMO's append hold** (every write that grows the file takes it for the whole call, so an append is one piece) and **a stream's seek
//! hold** (two threads that share a descriptor do not interleave). Both are one [`HoldState`] and one list of waiters ([`HoldWaiter`] nodes on the waiters' own stacks), kept
//! under one lock the owner names: the family's `VMO` lock for the append hold, the stream object's `OBJ` for the seek hold. This module is pure: it names no lock and no
//! hardware; the kernel holds the lock, wakes by thread id and sleeps (`kernel/src/user/hold.rs`), the host tests run the rules over a `Vec` ([`VecQueue`]) and the donation
//! graph of their own.
//!
//! * **Order.** A thread that finds the hold taken links its node at the back. Release hands the hold to **the first waiter only**: it is unlinked, marked granted (the last
//!   touch of its node by anyone but its owner) and woken by the caller. No wake-all.
//! * **Leave.** A waiter killed or interrupted unlinks its own node in O(1), under the same lock. A node already granted is the holder's: the waiter owns the hold and must
//!   release it.
//! * **Lending.** The holder runs at the best priority of those waiting, kept as **one number** (`best`, from a 64-bit mask of waiting priorities with a count each: O(1)) and
//!   applied through **one donation edge**, the first waiter's: the first waiter is lifted to `best` (`donate::set_lift`) and lends to the holder (`Kind::Hold`). At a hand-over
//!   the new first waiter takes the edge and the recomputed `best`; no edge of any other waiter is moved (`settle`).
//! * **No allocation, no scan.** Linking, leaving and releasing touch the node, its neighbours, the counts and at most two donation edges.

use crate::donate::{self, Change, Graph, Kind};
use crate::pager::{ListNode, WaitHead};
use crate::sched::{Prio, Tid, PRIO_MAX};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// How many priorities the counts cover.
const PRIOS: usize = PRIO_MAX as usize + 1;

/// One thread's wait for a hold: on its own stack for the length of the wait, linked into the hold's list and unlinked only under the hold's lock, and never freed while
/// linked (the waiter's exit always unlinks it, or sees it granted). `granted` is the one word the waiter reads without the lock (`Acquire`, after the granter's `Release`).
#[derive(Debug)]
pub struct HoldWaiter {
    tid: Tid,
    prio: Prio,
    granted: AtomicBool,
    gone: AtomicBool,
    prev: AtomicUsize,
    next: AtomicUsize,
    linked: AtomicBool,
}

impl HoldWaiter {
    /// Thread `tid`'s record of a wait at priority `prio`, linked by nobody yet.
    pub const fn new(tid: Tid, prio: Prio) -> HoldWaiter {
        HoldWaiter {
            tid,
            prio,
            granted: AtomicBool::new(false),
            gone: AtomicBool::new(false),
            prev: AtomicUsize::new(0),
            next: AtomicUsize::new(0),
            linked: AtomicBool::new(false),
        }
    }

    /// The waiting thread.
    pub fn tid(&self) -> Tid {
        self.tid
    }

    /// The priority the waiter queued at.
    pub fn prio(&self) -> Prio {
        self.prio
    }

    /// Has the hold been handed to this waiter (`Acquire`: the node is unlinked and the waiter's own once this is true)?
    pub fn is_granted(&self) -> bool {
        self.granted.load(Ordering::Acquire)
    }

    /// Did the hold go (its stream was destroyed) and not pass to this waiter (`Acquire`; read after [`HoldWaiter::is_granted`])?
    pub fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Acquire)
    }

    /// The mark of a hold that went: gone first, then granted, the last touch of the node.
    pub fn set_gone(&self) {
        self.gone.store(true, Ordering::Release);
        self.set_granted();
    }

    /// The hand-over's mark, the last touch of the node by anyone but its owner (`Release`).
    pub fn set_granted(&self) {
        self.granted.store(true, Ordering::Release);
    }
}

impl ListNode for HoldWaiter {
    fn prev(&self) -> usize {
        self.prev.load(Ordering::Relaxed)
    }
    fn next(&self) -> usize {
        self.next.load(Ordering::Relaxed)
    }
    fn set_prev(&self, a: usize) {
        self.prev.store(a, Ordering::Relaxed);
    }
    fn set_next(&self, a: usize) {
        self.next.store(a, Ordering::Relaxed);
    }
    fn is_linked(&self) -> bool {
        self.linked.load(Ordering::Acquire)
    }
    fn set_linked(&self, on: bool) {
        self.linked.store(on, Ordering::Release);
    }
}

impl Drop for HoldWaiter {
    /// A node is never freed while linked: the hold's list would reach freed memory.
    fn drop(&mut self) {
        assert!(
            !self.linked.load(Ordering::Acquire),
            "a hold waiter's node was freed while linked"
        );
    }
}

/// An abstract queue of waiters' nodes, in order (the kernel's is `klock::waitlist::WaitList<HoldWaiter>`, the host model's a `Vec`). Every `Id` given to a method is
/// linked, but for [`Queue::link_back`]'s (on no list).
pub trait Queue {
    /// A node's name.
    type Id: Copy + Eq;
    /// The first node.
    fn first(&self) -> Option<Self::Id>;
    /// The node's thread and priority.
    fn who(&self, id: Self::Id) -> (Tid, Prio);
    /// Link `id` as the last.
    fn link_back(&mut self, id: Self::Id);
    /// Unlink `id`.
    fn unlink(&mut self, id: Self::Id);
    /// Mark `id`, which was unlinked, granted: the last touch of the node.
    fn grant(&mut self, id: Self::Id);
    /// Mark `id`, which was unlinked, as a waiter whose hold went: the last touch of the node.
    fn abolish(&mut self, id: Self::Id);
}

/// The hold's words, all under the lock its owner names (module comment).
#[derive(Clone, Debug)]
pub struct HoldState {
    /// The thread that has the hold (0: nobody).
    holder: Tid,
    /// How many threads wait, and how many at each priority, with a mask of the non-zero counts (`best` is its top bit, O(1)).
    n: u32,
    mask: u64,
    count: [u32; PRIOS],
    /// The first waiter that lends now (0: none), the holder it lends to, and the lift it was given.
    lent: Tid,
    lent_to: Tid,
    lifted: Prio,
}

impl Default for HoldState {
    fn default() -> Self {
        HoldState::new()
    }
}

/// How an [`HoldState::acquire`] went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Acquired {
    /// The caller has the hold.
    Held,
    /// The caller's node is linked, waiting: it sleeps until it is granted (or leaves).
    Queued,
}

/// A hold and its list's head: the pair the kernel keeps in a file's record and in a stream's.
#[derive(Clone, Debug, Default)]
pub struct HoldRec {
    /// The head of the list of waiters (the kernel turns it into a `WaitList<HoldWaiter>`).
    pub head: WaitHead,
    pub st: HoldState,
}

impl HoldRec {
    pub const fn new() -> HoldRec {
        HoldRec {
            head: WaitHead::new(),
            st: HoldState::new(),
        }
    }
}

impl HoldState {
    pub const fn new() -> HoldState {
        HoldState {
            holder: 0,
            n: 0,
            mask: 0,
            count: [0; PRIOS],
            lent: 0,
            lent_to: 0,
            lifted: 0,
        }
    }

    /// The thread that has the hold.
    pub fn holder(&self) -> Tid {
        self.holder
    }

    /// How many threads wait.
    pub fn waiting(&self) -> u32 {
        self.n
    }

    /// The best priority among those waiting (0 when none).
    pub fn best(&self) -> Prio {
        if self.mask == 0 {
            0
        } else {
            63u32.saturating_sub(self.mask.leading_zeros()) as Prio
        }
    }

    /// Does nobody have the hold and nobody wait?
    pub fn is_free(&self) -> bool {
        self.holder == 0 && self.n == 0
    }

    fn add(&mut self, p: Prio) {
        let i = (p as usize).min(PRIOS.saturating_sub(1));
        if let Some(c) = self.count.get_mut(i) {
            *c = c.saturating_add(1);
        }
        self.mask |= 1u64.checked_shl(i as u32).unwrap_or(0);
        self.n = self.n.saturating_add(1);
    }

    fn sub(&mut self, p: Prio) {
        let i = (p as usize).min(PRIOS.saturating_sub(1));
        debug_assert!(
            self.count.get(i).is_some_and(|&c| c > 0) && self.n > 0,
            "a waiter taken that was not counted"
        );
        if let Some(c) = self.count.get_mut(i) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                self.mask &= !1u64.checked_shl(i as u32).unwrap_or(0);
            }
        }
        self.n = self.n.saturating_sub(1);
    }

    /// Thread `tid`, at priority `prio`, asks for the hold, its node being `id` (on no list), under the hold's lock. Free: it has it. Taken: its node is linked at the back
    /// and the lend is made (the first waiter lends to the holder at the best priority waiting).
    pub fn acquire<Q: Queue + ?Sized, G: Graph>(
        &mut self,
        q: &mut Q,
        g: &G,
        id: Q::Id,
        tid: Tid,
        sink: &mut dyn FnMut(Change),
    ) -> Acquired {
        if self.holder == 0 {
            debug_assert!(self.n == 0, "waiters on a free hold");
            self.holder = tid;
            return Acquired::Held;
        }
        debug_assert!(self.holder != tid, "a thread asks for a hold it has");
        let (_, p) = q.who(id);
        q.link_back(id);
        self.add(p);
        self.settle(q, g, sink);
        Acquired::Queued
    }

    /// The holder `tid` lets go, under the hold's lock: the first waiter, if any, has it and is returned to be woken (its node is marked granted; **the node is the
    /// waiter's from then on**, so nothing here touches it again). The lend moves to the next first waiter at the recomputed best priority.
    pub fn release<Q: Queue + ?Sized, G: Graph>(
        &mut self,
        q: &mut Q,
        g: &G,
        tid: Tid,
        sink: &mut dyn FnMut(Change),
    ) -> Option<Tid> {
        if self.holder != tid {
            // (the hold went with its stream: `abolish` left nobody holding it)
            return None;
        }
        let Some(id) = q.first() else {
            self.holder = 0;
            self.settle(q, g, sink);
            return None;
        };
        if cfg!(feature = "fault-hold-release-wakes-nobody") {
            // (the negative control: the holder lets go and nobody is told)
            self.holder = 0;
            return None;
        }
        let (next, p) = q.who(id);
        q.unlink(id);
        self.sub(p);
        self.holder = next;
        // (the lend the new holder made as first waiter ends, and the next first waiter lends to it: `settle`)
        self.settle(q, g, sink);
        q.grant(id);
        Some(next)
    }

    /// The hold goes (its stream is destroyed), under the hold's lock: up to `out.len()` waiters are unlinked, marked gone and returned (their threads, for the caller to wake
    /// with the lock let go), and the lend ends. How many; the caller wakes them and calls again until a call returns fewer than `out.len()`.
    pub fn abolish<Q: Queue + ?Sized, G: Graph>(
        &mut self,
        q: &mut Q,
        g: &G,
        out: &mut [Tid],
        sink: &mut dyn FnMut(Change),
    ) -> usize {
        let mut n = 0usize;
        while n < out.len() {
            let Some(id) = q.first() else { break };
            let (tid, p) = q.who(id);
            q.unlink(id);
            self.sub(p);
            if let Some(slot) = out.get_mut(n) {
                *slot = tid;
            }
            n = n.saturating_add(1);
            // (the lend is the first waiter's: it is made again for the next one below, or not at all)
            self.settle(q, g, sink);
            q.abolish(id);
        }
        if self.n == 0 {
            // (no waiter: nobody lends, and the holder, if it still runs, finds the stream gone at its next section)
            self.holder = 0;
            self.settle(q, g, sink);
        }
        n
    }

    /// A waiter that was killed or interrupted leaves, under the hold's lock: its node comes off the list if it is still on it. `true`: it left the queue (the hold is not its
    /// own); `false`: the hold was handed to it already (`granted`, read in this same hold): it has the hold and must release it.
    pub fn leave<Q: Queue + ?Sized, G: Graph>(
        &mut self,
        q: &mut Q,
        g: &G,
        id: Q::Id,
        granted: bool,
        sink: &mut dyn FnMut(Change),
    ) -> bool {
        if granted {
            return false;
        }
        let (_, p) = q.who(id);
        q.unlink(id);
        self.sub(p);
        self.settle(q, g, sink);
        true
    }

    /// Make the lend what the queue says: the first waiter lifted to the best priority waiting and lending to the holder, and nobody else. A first waiter that is the one
    /// already lending, to the same holder, is only re-lifted if the best changed.
    fn settle<Q: Queue + ?Sized, G: Graph>(&mut self, q: &Q, g: &G, sink: &mut dyn FnMut(Change)) {
        let first = q.first().map(|id| q.who(id).0).unwrap_or(0);
        let want = if self.holder == 0 { 0 } else { first };
        if self.lent != 0 && (self.lent != want || self.lent_to != self.holder) {
            donate::revoke_to(g, self.lent, self.lent_to, sink);
            donate::set_lift(g, self.lent, 0, sink);
            self.lent = 0;
            self.lent_to = 0;
            self.lifted = 0;
        }
        if want == 0 {
            return;
        }
        let best = self.best();
        if self.lent == 0 {
            donate::set_lift(g, want, best, sink);
            // (a refused lend, a cycle or a chain too long, leaves the waiter queued and woken in turn all the same, as a fence sleeper is)
            let _ = donate::donate(g, (want, self.holder), Kind::Hold, sink);
            self.lent = want;
            self.lent_to = self.holder;
            self.lifted = best;
        } else if best != self.lifted {
            donate::set_lift(g, want, best, sink);
            self.lifted = best;
        }
    }

    /// The waiter `tid` is about to go (a thread that leaves the donation graph keeps no lift): nothing to do here but a check, for the host model's audit.
    pub fn audit(&self, waiting: &[(Tid, Prio)]) -> Result<(), alloc::string::String> {
        let mut count = [0u32; PRIOS];
        for &(_, p) in waiting {
            if let Some(c) = count.get_mut((p as usize).min(PRIOS.saturating_sub(1))) {
                *c = c.saturating_add(1);
            }
        }
        if count != self.count || waiting.len() as u32 != self.n {
            return Err(alloc::string::String::from(
                "the counts are not the waiters'",
            ));
        }
        let mask = count.iter().enumerate().fold(0u64, |m, (i, &c)| {
            if c > 0 {
                m | 1u64.checked_shl(i as u32).unwrap_or(0)
            } else {
                m
            }
        });
        if mask != self.mask {
            return Err(alloc::string::String::from("the mask is not the counts'"));
        }
        if self.holder == 0 && self.n > 0 {
            return Err(alloc::string::String::from("waiters on a free hold"));
        }
        Ok(())
    }
}

/// A `Vec` model of the queue for the host tests: nodes made up front, the linked ones in order.
#[derive(Debug, Default, Clone)]
pub struct VecQueue {
    /// Every node ever made: `(tid, prio, granted)`.
    pub recs: alloc::vec::Vec<(Tid, Prio, bool)>,
    /// The linked nodes, in order.
    pub list: alloc::vec::Vec<usize>,
}

impl VecQueue {
    /// A node for `tid` at `prio`, not linked: its index.
    pub fn make(&mut self, tid: Tid, prio: Prio) -> usize {
        self.recs.push((tid, prio, false));
        self.recs.len().saturating_sub(1)
    }

    /// Was node `i` granted?
    pub fn granted(&self, i: usize) -> bool {
        self.recs.get(i).is_some_and(|r| r.2)
    }

    /// The waiting threads and priorities, in order.
    pub fn waiting(&self) -> alloc::vec::Vec<(Tid, Prio)> {
        self.list
            .iter()
            .filter_map(|&i| self.recs.get(i).map(|r| (r.0, r.1)))
            .collect()
    }
}

impl Queue for VecQueue {
    type Id = usize;
    fn first(&self) -> Option<usize> {
        self.list.first().copied()
    }
    fn who(&self, id: usize) -> (Tid, Prio) {
        self.recs.get(id).map_or((0, 0), |r| (r.0, r.1))
    }
    fn link_back(&mut self, id: usize) {
        self.list.push(id);
    }
    fn unlink(&mut self, id: usize) {
        self.list.retain(|&x| x != id);
    }
    fn grant(&mut self, id: usize) {
        if let Some(r) = self.recs.get_mut(id) {
            r.2 = true;
        }
    }
    fn abolish(&mut self, id: usize) {
        if let Some(r) = self.recs.get_mut(id) {
            r.2 = true;
        }
    }
}
