//! A writer whose job is at its limit waits for its own dirty file pages to be written back (STR6, OD394; KERNEL-V1-SPEC amendment of 2026-12-20, item 6).
//!
//! **What is counted.** Every job has a [`Level`]: `paid`, the number of pages of pager's files that the job **and every job below it** pays for (`dirty_paid`: a page whose payer is a
//! job other than its VMO's; so 0 means nothing a writer of this subtree could wait for, and the count is **not stocked**, a stocked counter reads above 0 with nothing dirty),
//! `waiting`, how many writers are linked on the level's list (**the one word a credit reads**, so that a credit of a level with no waiter touches no lock, the root's above all), and
//! `owed`, the pages credited at the level that no wake has used yet.
//!
//! **The wait** (the kernel's, `user::stream`): a writer refused at job `J` (the refusing level the ledger names) with `J`'s count 0 fails with QUOTA. Otherwise it **links its node** on
//! `J`'s list (`Level::arrive`: `waiting` raised, a `SeqCst` fence, then the link, under `J`'s lock), **then looks again** (the charge itself is the look: it is made again by the section), and
//! sleeps only if the room is still not there. A step that lowers the count (a writeback's repay, a cut, a decommit, the VMO's end) calls [`Level::credited`] at each level it credits:
//! `SeqCst` fence, then a load of `waiting`: the waiter's raise and the credit's lowering are a store-load pair on both sides, so either the look sees the room or the credit sees the waiter
//! (the negative control `fault-dirty-link-after-look` links after the look and strands the writer).
//! **The wake** is [`Level::wake`]: with the family's lock let go, up to `owed` writers, **first come first served and no more than pages came back**, are unlinked and marked woken, their
//! threads returned for the caller to wake; a woken writer charges again and, if another took the room, links at the **back** (it never jumps the queue, so that the writers it woke before it are woken before it is woken again). The wake of `wake all` (the negative control
//! `fault-dirty-wake-all`) fails the count assertion.
//!
//! This module is pure: it names no lock and no hardware; the queue is the caller's ([`DQueue`]: the kernel's is `klock::waitlist::WaitList<DirtyWaiter>`, the host model's a `Vec`).

use crate::pager::ListNode;
use crate::sched::Tid;
use crate::sync::{fence, AtomicU32, AtomicU64, Ordering};
// (a node is plain `core` atomics, as `HoldWaiter`'s: it is not part of the loom models, whose queue is a `Vec`)
use core::sync::atomic::{AtomicBool, AtomicUsize};

/// Some level was put on the stack of levels owed a wake since the kernel last looked (`take_owed`): the kernel's section end asks it with one swap and leaves the wake to its memory worker. A
/// static, not a field: the section end has no ledger in hand. (Spurious in a host test with several ledgers: a look at an empty stack.)
static OWED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// A level was put on the stack of levels owed a wake.
pub fn note_owed() {
    OWED.store(true, core::sync::atomic::Ordering::SeqCst);
}

/// Was a level put on the stack since the last call? The caller then queues the wake (the flag is cleared first, so that a push that follows sets it again).
pub fn take_owed() -> bool {
    // (a load first: the section end asks it every time, and a swap is a write to a line every hart shares)
    OWED.load(core::sync::atomic::Ordering::SeqCst)
        && OWED.swap(false, core::sync::atomic::Ordering::SeqCst)
}

/// A file VMO's name outside its family: its uid and its place (`VmoRef`'s two words).
pub type VmoKey = (u64, u64);

/// One thread's wait at a level, on its own stack for the length of the wait: linked into the level's list and unlinked only under the level's job lock, and never freed while linked
/// (the writer's exit always unlinks it, or sees it woken first).
#[derive(Debug)]
pub struct DirtyWaiter {
    tid: Tid,
    woken: AtomicBool,
    prev: AtomicUsize,
    next: AtomicUsize,
    linked: AtomicBool,
}

impl DirtyWaiter {
    /// Thread `tid`'s record of a wait, linked by nobody yet.
    pub const fn new(tid: Tid) -> DirtyWaiter {
        DirtyWaiter {
            tid,
            woken: AtomicBool::new(false),
            prev: AtomicUsize::new(0),
            next: AtomicUsize::new(0),
            linked: AtomicBool::new(false),
        }
    }

    /// The waiting thread.
    pub fn tid(&self) -> Tid {
        self.tid
    }

    /// Has a wake taken this node off its list (`Acquire`: the node is the writer's own once this is true)?
    pub fn is_woken(&self) -> bool {
        self.woken.load(Ordering::Acquire)
    }

    /// The wake's mark, the last touch of the node by anyone but its owner (`Release`).
    pub fn set_woken(&self) {
        self.woken.store(true, Ordering::Release);
    }

    /// The node is to be linked again (the writer was woken and found the room taken): the mark is cleared first, while the node is on no list.
    pub fn rearm(&self) {
        self.woken.store(false, Ordering::Release);
    }
}

impl ListNode for DirtyWaiter {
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

impl Drop for DirtyWaiter {
    /// A node is never freed while linked: the level's list would reach freed memory.
    fn drop(&mut self) {
        assert!(
            !self.linked.load(Ordering::Acquire),
            "a dirty waiter's node was freed while linked"
        );
    }
}

/// An abstract queue of waiters' nodes, in order (the kernel's is `klock::waitlist::WaitList<DirtyWaiter>`, the host model's a `Vec`).
pub trait DQueue {
    /// A node's name.
    type Id: Copy + Eq;
    /// The first node.
    fn first(&self) -> Option<Self::Id>;
    /// The node's thread.
    fn who(&self, id: Self::Id) -> Tid;
    /// Link `id` (on no list) as the last.
    fn link_back(&mut self, id: Self::Id);
    /// Unlink `id`.
    fn unlink(&mut self, id: Self::Id);
    /// Is `id` linked (the node's own flag)?
    fn linked(&self, id: Self::Id) -> bool;
    /// Mark `id`, which was unlinked, woken: the last touch of the node.
    fn mark_woken(&mut self, id: Self::Id);
}

/// One job's counts for the wait (a word each, no lock): see the module comment.
#[derive(Debug, Default)]
pub struct Level {
    /// Pages of pager's files this job and every job below it pays for. Not stocked.
    pub paid: AtomicU64,
    /// Writers linked on this level's list. A credit reads it with no lock.
    pub waiting: AtomicU32,
    /// Pages credited at this level, not yet used to wake a writer.
    pub owed: AtomicU64,
}

impl Level {
    /// A level with nothing counted.
    pub fn new() -> Level {
        Level {
            paid: AtomicU64::new(0),
            waiting: AtomicU32::new(0),
            owed: AtomicU64::new(0),
        }
    }

    /// The count: pages this job and the jobs below it pay for.
    pub fn count(&self) -> u64 {
        self.paid.load(Ordering::SeqCst)
    }

    /// A writer arrives, under the level's lock: the word the credits read is raised **first**, a fence, and then the node is linked at the back. The caller looks for the room **after** this (a retry of its charge). The count is read here too: `false` says it is 0, so that nothing will ever be credited and the
    /// writer must not wait (the node is not linked then).
    pub fn arrive<Q: DQueue + ?Sized>(&self, q: &mut Q, id: Q::Id) -> bool {
        if cfg!(feature = "fault-dirty-link-after-look") {
            // (the negative control: the count is looked at before the word is raised, so a credit that came between sees no waiter)
            if self.paid.load(Ordering::SeqCst) == 0 {
                return false;
            }
            self.waiting.fetch_add(1, Ordering::SeqCst);
        } else {
            self.waiting.fetch_add(1, Ordering::SeqCst);
            fence(Ordering::SeqCst);
            if self.paid.load(Ordering::SeqCst) == 0 {
                self.waiting.fetch_sub(1, Ordering::SeqCst);
                return false;
            }
        }
        // (always at the back: a writer that was woken and found the room gone does not jump the queue, or the writers behind it would never be woken)
        q.link_back(id);
        true
    }

    /// The writer's exit, under the level's lock: its node is taken off the list if it is still on it. `true`: it was linked and is off now (no wake took it); `false`: a wake had taken it
    /// (the node is marked woken and the writer's own).
    pub fn leave<Q: DQueue + ?Sized>(&self, q: &mut Q, id: Q::Id) -> bool {
        if !q.linked(id) {
            return false;
        }
        q.unlink(id);
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        true
    }

    /// `pages` pages were credited at this level (the count was lowered by the caller first, and `everyone` says it reached 0 or the pages are a VMO's that ended): a fence, then a look at the word the writers raise. `true`: a writer is
    /// linked, and `owed` holds the pages, for [`Level::wake`] (the caller queues the level for it). **A count that reached 0, or a VMO that ended, owes one wake to every writer linked** (the number linked when the credit is made, not more): none of them has a page left to wait for
    /// (a count of 0), or a writer ended by the VMO's end sleeps for this credit alone, and each finds the room, or QUOTA, at its next look. No lock.
    pub fn credited(&self, pages: u64, everyone: bool) -> bool {
        fence(Ordering::SeqCst);
        if self.waiting.load(Ordering::SeqCst) == 0 {
            return false;
        }
        // (`everyone`: a count that reached 0, or the end of a VMO's entry: every writer **linked now** is owed one wake. The owed is raised **to** the writers linked, not by them, so that the
        // credits of one ending (a run settles once per payer) do not add up: the wake is bounded by the writers waiting at the credit, and the writers a wake sends back to the list's end are
        // not woken again for it. The pages of an ordinary credit add.)
        let waiting = u64::from(self.waiting.load(Ordering::SeqCst));
        if everyone {
            self.owed.fetch_max(waiting, Ordering::SeqCst);
        } else {
            // (the pages that came back, no more than the writers linked: more would only wake a writer that has come back to the list again)
            self.add_owed_up_to(pages, waiting);
        }
        true
    }

    fn add_owed_up_to(&self, n: u64, cap: u64) {
        let mut o = self.owed.load(Ordering::SeqCst);
        while let Err(now) = self.owed.compare_exchange(
            o,
            o.saturating_add(n).min(cap.max(o)),
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            o = now;
        }
    }

    /// The wake, under the level's lock: up to as many writers as pages are owed and `out` has room for are taken off the list, first come first served, marked woken, and their threads
    /// put in `out`. Returns how many, and whether pages are still owed with writers still linked (the caller calls again).
    pub fn wake<Q: DQueue + ?Sized>(&self, q: &mut Q, out: &mut [Tid]) -> (usize, bool) {
        let owed = self.owed.swap(0, Ordering::SeqCst);
        let budget = if cfg!(feature = "fault-dirty-wake-all") {
            // (the negative control: every writer is woken, whatever came back)
            usize::MAX
        } else {
            usize::try_from(owed).unwrap_or(usize::MAX)
        };
        let mut n = 0usize;
        while n < budget && n < out.len() {
            let Some(id) = q.first() else { break };
            let tid = q.who(id);
            q.unlink(id);
            self.waiting.fetch_sub(1, Ordering::SeqCst);
            if let Some(slot) = out.get_mut(n) {
                *slot = tid;
            }
            n = n.saturating_add(1);
            // (the last touch: the writer may free the node as soon as it reads this)
            q.mark_woken(id);
        }
        let left = owed.saturating_sub(n as u64);
        let more = left > 0 && q.first().is_some();
        if more {
            self.add_owed_up_to(left, u64::from(self.waiting.load(Ordering::SeqCst)));
        }
        (n, more)
    }
}

/// A queue over a `Vec` (the host model's): nodes are numbers, with a thread each.
#[derive(Debug, Default)]
pub struct VecDQueue {
    /// The linked nodes, first first.
    pub nodes: alloc::vec::Vec<(usize, Tid)>,
    /// The nodes marked woken.
    pub woken: alloc::vec::Vec<usize>,
    /// The thread of each node ever linked.
    tids: alloc::vec::Vec<(usize, Tid)>,
}

impl VecDQueue {
    /// Name node `id` as thread `tid`'s, before it is linked.
    pub fn name(&mut self, id: usize, tid: Tid) {
        self.tids.retain(|(i, _)| *i != id);
        self.tids.push((id, tid));
    }

    /// Has node `id` been marked woken?
    pub fn is_woken(&self, id: usize) -> bool {
        self.woken.contains(&id)
    }

    /// Clear node `id`'s woken mark (it is linked again).
    pub fn rearm(&mut self, id: usize) {
        self.woken.retain(|i| *i != id);
    }
}

impl DQueue for VecDQueue {
    type Id = usize;

    fn first(&self) -> Option<usize> {
        self.nodes.first().map(|n| n.0)
    }

    fn who(&self, id: usize) -> Tid {
        self.tids
            .iter()
            .find(|(i, _)| *i == id)
            .map_or(0, |(_, t)| *t)
    }

    fn link_back(&mut self, id: usize) {
        let t = self.who(id);
        self.nodes.push((id, t));
    }

    fn unlink(&mut self, id: usize) {
        self.nodes.retain(|n| n.0 != id);
    }

    fn linked(&self, id: usize) -> bool {
        self.nodes.iter().any(|n| n.0 == id)
    }

    fn mark_woken(&mut self, id: usize) {
        self.woken.push(id);
    }
}

/// How a writer's sleep for write-back ended (STR6, the kernel's `pager_wait_writeback`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WbEnd {
    /// A wake took the writer's node off its job's list: pages came back.
    Woken,
    /// The wait ended with no wake and no failure (the write is tried again, the node still linked).
    Again,
    /// The VMO has nothing dirty or in transit: a write-back has nothing to give back.
    Nothing,
    /// The pager's wait ended with this status (its death, or a permanent failure of the write-back).
    Pager(abi::status::Status),
    /// A kill or an interrupt ended the wait.
    Stopped,
}

/// The last word on a sleep's end: a wake that came before another end took effect is the wake (the pages the VMO had were what it was for, and the writer's room is there), **except** a stop:
/// the stop's own call takes the interrupt flag, and the wake is passed on when the node leaves the list.
pub fn settle(r: WbEnd, woken: bool) -> WbEnd {
    if woken && matches!(r, WbEnd::Nothing | WbEnd::Pager(_) | WbEnd::Again) {
        WbEnd::Woken
    } else {
        r
    }
}

/// What a writer does when the search for a VMO finds none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoPick {
    /// A wake has come: it is the writer's, and it charges again.
    Woken,
    /// Sleep on the node alone: an event that is **certain** is coming for it (see [`none_found`]).
    Sleep,
    /// Look at the charge once more (the first time only).
    Retry,
    /// No VMO is left to ask and no certain event is coming: QUOTA.
    Quota,
}

/// What a writer does when its search for a VMO to ask finds none (it was not woken: `woken`), by the rule of **sleeping only on an event that is provably certain**:
///
/// 1. the level's count reads 0 (`count_zero`): the credit that lowered it ran before the writer's read, the writer has been linked since before that, so the wake of everyone is certain;
/// 2. the entry of a VMO that **ended** is still held by its payer (`ended_held`): its removal, in a step of the VMO's drain, wakes every writer linked;
///
/// Otherwise the charge is looked at once more (`looked` says it was), then QUOTA (a refusal is a plain failure: CONCURRENCY rule 4). No walk of the subtree and no guess.
pub fn none_found(woken: bool, (count_zero, ended_held): (bool, bool), looked: bool) -> NoPick {
    if woken {
        NoPick::Woken
    } else if count_zero || ended_held {
        NoPick::Sleep
    } else if !looked {
        NoPick::Retry
    } else {
        NoPick::Quota
    }
}

/// Do the interrupts get their turn before the next search (the second and every later one of one wait: a search is a walk of the level's subtree)?
pub fn window_before_pick(tried: usize) -> bool {
    tried > 0
}
