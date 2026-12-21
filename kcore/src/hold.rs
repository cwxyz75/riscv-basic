//! A hold: one thread at a time has it, the others wait in order and lend their priority to the one that has it (STR1, OD394; KERNEL-V1-SPEC amendment of 2026-12-20; STR14, D23 rule B).
//!
//! Two holds of this shape exist: **a file VMO's append hold** (every write that grows the file takes it for the whole call, so an append is one piece) and **a stream's seek
//! hold** (two threads that share a descriptor do not interleave). Both are one [`HoldState`] and one list of waiters ([`HoldWaiter`] nodes on the waiters' own stacks), kept
//! under the lock of the VMO's family (`VMO`), which also holds the stream's record, so a stream's destruction and its waiters' leaving meet in one lock. This module is pure: it
//! names no lock and no hardware; the kernel holds the lock, wakes by thread id and sleeps (`kernel/src/user/stream.rs`), the host tests run the rules over a `Vec`
//! ([`VecQueue`]) and the donation graph of their own.
//!
//! * **Order.** A thread that finds the hold taken links its node at the back. Release hands the hold to **the first waiter only**: it is unlinked, marked granted (the last
//!   touch of its node by anyone but its owner) and woken by the caller. No wake-all.
//! * **Leave.** A waiter killed or interrupted unlinks its own node in O(1), under the same lock. A node already granted is the holder's: the waiter owns the hold and must
//!   release it.
//! * **Lending (rule B).** The hold has **its own node in the donation graph** ([`donate::HOLD_TAG`], made with the record by [`HoldNodes`]). Every waiter lends to the node
//!   (`Kind::Hold`) and the node lends to the holder (`Kind::HoldOwner`), so the holder runs at the best **current** priority of the waiters: the node's priority is the top of
//!   its donors' summary (O(1)), and a waiter's change of priority (a donation to it, `thread_set_sched`, a job's clamp) reaches the holder by the walk the graph makes for every
//!   other change, one node lock at a time, never taking the family's lock. A hold counts two edges against `MAX_DONATION_DEPTH`; a lend the graph refuses is the waiter's own
//!   (`hold -> holder` is made first), leaves it queued and served in turn, and is counted (`refused`). The order of the queue is not touched by any of it.
//! * **No allocation, no scan.** Linking, leaving and releasing touch the node, its neighbours, the count and at most three donation edges, whatever the number of waiters.

use crate::donate::{self, Change, DonateError, Graph, Kind};
use crate::pager::{ListNode, WaitHead};
use crate::sched::Tid;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// One thread's wait for a hold: on its own stack for the length of the wait, linked into the hold's list and unlinked only under the hold's lock, and never freed while
/// linked (the waiter's exit always unlinks it, or sees it granted). `granted` is the one word the waiter reads without the lock (`Acquire`, after the granter's `Release`).
/// It holds no priority: what a waiter lends is its **current** priority, which the donation graph carries (STR14).
#[derive(Debug)]
pub struct HoldWaiter {
    tid: Tid,
    granted: AtomicBool,
    gone: AtomicBool,
    prev: AtomicUsize,
    next: AtomicUsize,
    linked: AtomicBool,
}

impl HoldWaiter {
    /// Thread `tid`'s record of a wait, linked by nobody yet.
    pub const fn new(tid: Tid) -> HoldWaiter {
        HoldWaiter {
            tid,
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
    /// The node's thread.
    fn who(&self, id: Self::Id) -> Tid;
    /// Link `id` as the last.
    fn link_back(&mut self, id: Self::Id);
    /// Unlink `id`.
    fn unlink(&mut self, id: Self::Id);
    /// Mark `id`, which was unlinked, granted: the last touch of the node.
    fn grant(&mut self, id: Self::Id);
    /// Mark `id`, which was unlinked, as a waiter whose hold went: the last touch of the node.
    fn abolish(&mut self, id: Self::Id);
}

/// Who makes and retires the donation graph's **hold nodes** (STR14): kcore names it and is given it on every path that makes or drops a hold. The kernel's is a sharded table
/// read under the epoch; the host's makes nodes in its graph. **Both run outside the family's section**: the make before the section that publishes the record that owns the node,
/// the retire after the section that took the record out (the epoch's retire may reclaim, which must not happen under `VMO`).
pub trait HoldNodes {
    /// A new node, which lends to nobody and is lent to by nobody. `None`: no memory (nothing made).
    fn make(&mut self) -> Option<Tid>;
    /// The node `id` is no longer anyone's: it is marked gone (no edge is made to or from it) and freed once no walk can stand on it. Its edges have been ended by the record's owner.
    fn retire(&mut self, id: Tid);
}

/// The hold nodes of a store that has no donation graph (a host test of something other than priorities): numbers that find no node anywhere, so the holds queue and hand over in
/// order and lend nothing. Each accessor of such a test owns one (its own count: no global state). The kernel never uses it.
#[derive(Debug, Default)]
pub struct UnlinkedNodes {
    next: u64,
}

impl HoldNodes for UnlinkedNodes {
    fn make(&mut self) -> Option<Tid> {
        self.next = self.next.wrapping_add(1);
        Some(donate::hold_id(self.next))
    }
    fn retire(&mut self, _id: Tid) {}
}

/// The refusals of the graph that the kernel counts (`DONATIONS_REFUSED`): a lend refused for a cycle or a chain too long. `NoThread` (a node that went with its stream, a
/// thread that is leaving) is not one.
pub fn counted(e: DonateError) -> bool {
    matches!(e, DonateError::Cycle | DonateError::TooDeep)
}

/// The hold's words, all under the lock its owner names (module comment).
#[derive(Clone, Debug)]
pub struct HoldState {
    /// The thread that has the hold (0: nobody).
    holder: Tid,
    /// How many threads wait.
    n: u32,
    /// The hold's node in the donation graph (made with the record, retired after it goes), and the holder its `HoldOwner` edge was made to (0: none, because nobody waits or
    /// the graph refused it: the next contended acquire and the next hand-over make it again).
    node: Tid,
    owner: Tid,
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
#[derive(Clone, Debug)]
pub struct HoldRec {
    /// The head of the list of waiters (the kernel turns it into a `WaitList<HoldWaiter>`).
    pub head: WaitHead,
    pub st: HoldState,
}

impl HoldRec {
    /// A free hold whose donation node is `node`.
    pub const fn new(node: Tid) -> HoldRec {
        HoldRec {
            head: WaitHead::new(),
            st: HoldState::new(node),
        }
    }
}

impl HoldState {
    pub const fn new(node: Tid) -> HoldState {
        HoldState {
            holder: 0,
            n: 0,
            node,
            owner: 0,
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

    /// The hold's node in the donation graph.
    pub fn node(&self) -> Tid {
        self.node
    }

    /// The holder the node lends to now (0: nobody: no waiter, or the graph refused the edge).
    pub fn owner(&self) -> Tid {
        self.owner
    }

    /// Does nobody have the hold and nobody wait?
    pub fn is_free(&self) -> bool {
        self.holder == 0 && self.n == 0
    }

    /// Count what the graph refused (`refused` is the caller's count of refusals to add to `DONATIONS_REFUSED`).
    fn note(r: Result<(), DonateError>, refused: &mut u32) -> bool {
        match r {
            Ok(()) => true,
            Err(e) => {
                if counted(e) {
                    *refused = refused.saturating_add(1);
                }
                false
            }
        }
    }

    /// The node lends to the holder, if it does not and somebody holds and waits: **one bounded attempt**, never a loop (a refusal is the documented clamp: the waiters lend nothing
    /// until the next contended acquire or hand-over tries again).
    fn make_owner<G: Graph>(&mut self, g: &G, sink: &mut dyn FnMut(Change), refused: &mut u32) {
        if self.owner == 0 && self.holder != 0 && self.n > 0 {
            let r = donate::donate(g, (self.node, self.holder), Kind::HoldOwner, sink);
            if Self::note(r, refused) {
                self.owner = self.holder;
            }
        }
    }

    /// End the node's edge to the holder it lends to, if it has one.
    fn end_owner<G: Graph>(&mut self, g: &G, sink: &mut dyn FnMut(Change)) {
        if self.owner != 0 {
            donate::revoke_to(g, self.node, self.owner, sink);
            self.owner = 0;
        }
    }

    /// Thread `tid` asks for the hold, its node being `id` (on no list), under the hold's lock. Free: it has it, and the uncontended path takes no node's lock. Taken: its node
    /// is linked at the back, the hold's node lends to the holder if it does not (made **first**, while the node has no donors, so that a cycle or a chain too long is
    /// refused on the waiter's own edge), then `tid` lends to the hold's node. What the graph refused is added to `refused`; a refused waiter stays queued, served in turn.
    pub fn acquire<Q: Queue + ?Sized, G: Graph>(
        &mut self,
        q: &mut Q,
        g: &G,
        id: Q::Id,
        tid: Tid,
        sink: &mut dyn FnMut(Change),
        refused: &mut u32,
    ) -> Acquired {
        if self.holder == 0 {
            debug_assert!(self.n == 0, "waiters on a free hold");
            self.holder = tid;
            return Acquired::Held;
        }
        debug_assert!(self.holder != tid, "a thread asks for a hold it has");
        q.link_back(id);
        self.n = self.n.saturating_add(1);
        self.make_owner(g, sink, refused);
        let _ = Self::note(
            donate::donate(g, (tid, self.node), Kind::Hold, sink),
            refused,
        );
        Acquired::Queued
    }

    /// The holder `tid` lets go, under the hold's lock: the first waiter, if any, has it and is returned to be woken (its node is marked granted; **the node is the
    /// waiter's from then on**, so nothing here touches it again). The hold's node stops lending to the old holder, the new holder stops lending to the node, and the node lends to
    /// the new holder if somebody still waits: three edge operations, the old holder's chain walked once.
    pub fn release<Q: Queue + ?Sized, G: Graph>(
        &mut self,
        q: &mut Q,
        g: &G,
        tid: Tid,
        sink: &mut dyn FnMut(Change),
        refused: &mut u32,
    ) -> Option<Tid> {
        if self.holder != tid {
            // (the hold went with its stream: `abolish` left nobody holding it)
            return None;
        }
        let Some(id) = q.first() else {
            self.holder = 0;
            self.end_owner(g, sink);
            return None;
        };
        if cfg!(feature = "fault-hold-release-wakes-nobody") {
            // (the negative control: the holder lets go and nobody is told)
            self.holder = 0;
            return None;
        }
        let next = q.who(id);
        q.unlink(id);
        self.n = self.n.saturating_sub(1);
        self.end_owner(g, sink);
        donate::revoke_to(g, next, self.node, sink);
        self.holder = next;
        self.make_owner(g, sink, refused);
        q.grant(id);
        Some(next)
    }

    /// The hold goes (its stream is destroyed), under the hold's lock: the node is marked gone (no edge is made to or from it again), up to `out.len()` waiters are unlinked,
    /// their edges to the node ended, marked gone and returned (their threads, for the caller to wake with the lock let go), and with the last one the node's edge to the holder
    /// ends. How many; the caller wakes them and calls again until a call returns fewer than `out.len()`.
    pub fn abolish<Q: Queue + ?Sized, G: Graph>(
        &mut self,
        q: &mut Q,
        g: &G,
        out: &mut [Tid],
        sink: &mut dyn FnMut(Change),
    ) -> usize {
        donate::leaving(g, self.node);
        let mut n = 0usize;
        while n < out.len() {
            let Some(id) = q.first() else { break };
            let tid = q.who(id);
            q.unlink(id);
            self.n = self.n.saturating_sub(1);
            // (the waiter's edge to the node, if the graph let it be made)
            donate::revoke_to(g, tid, self.node, sink);
            if let Some(slot) = out.get_mut(n) {
                *slot = tid;
            }
            n = n.saturating_add(1);
            q.abolish(id);
        }
        if self.n == 0 {
            // (no waiter: nobody lends, and the holder, if it still runs, finds the stream gone at its next section)
            self.end_owner(g, sink);
            self.holder = 0;
        }
        n
    }

    /// A waiter that was killed or interrupted leaves, under the hold's lock: its node comes off the list if it is still on it, its edge to the hold's node ends, with the last
    /// waiter the node's edge to the holder ends, and otherwise a node with no edge to the holder tries once to make it (`refused` counts a refusal, as at an acquire). `true`: it left the queue (the hold is not its own); `false`: the hold was handed to it already (`granted`, read in this same
    /// hold): it has the hold and must release it.
    pub fn leave<Q: Queue + ?Sized, G: Graph>(
        &mut self,
        q: &mut Q,
        g: &G,
        id: Q::Id,
        granted: bool,
        sink: &mut dyn FnMut(Change),
        refused: &mut u32,
    ) -> bool {
        if granted {
            return false;
        }
        let tid = q.who(id);
        q.unlink(id);
        self.n = self.n.saturating_sub(1);
        donate::revoke_to(g, tid, self.node, sink);
        if self.n == 0 {
            self.end_owner(g, sink);
        } else {
            // (the leaver's chain is gone: a node whose edge to the holder was refused, because a deep waiter made its chain too long, tries once more, so one deep waiter does not
            // stop the hold lending for everyone behind it: each event makes one bounded attempt)
            self.make_owner(g, sink, refused);
        }
        true
    }

    /// The counts a check of the host model makes: the waiters' threads in order, against what the hold says.
    pub fn audit(&self, waiting: &[Tid]) -> Result<(), alloc::string::String> {
        if waiting.len() as u32 != self.n {
            return Err(alloc::string::String::from("the count is not the waiters'"));
        }
        if self.holder == 0 && self.n > 0 {
            return Err(alloc::string::String::from("waiters on a free hold"));
        }
        if self.n == 0 && self.owner != 0 {
            return Err(alloc::string::String::from(
                "the node lends to a holder with nobody waiting",
            ));
        }
        if self.owner != 0 && self.owner != self.holder {
            return Err(alloc::string::String::from(
                "the node lends to a thread that does not have the hold",
            ));
        }
        Ok(())
    }
}

/// A `Vec` model of the queue for the host tests: nodes made up front, the linked ones in order.
#[derive(Debug, Default, Clone)]
pub struct VecQueue {
    /// Every node ever made: `(tid, granted)`.
    pub recs: alloc::vec::Vec<(Tid, bool)>,
    /// The linked nodes, in order.
    pub list: alloc::vec::Vec<usize>,
}

impl VecQueue {
    /// A node for `tid`, not linked: its index.
    pub fn make(&mut self, tid: Tid) -> usize {
        self.recs.push((tid, false));
        self.recs.len().saturating_sub(1)
    }

    /// Was node `i` granted?
    pub fn granted(&self, i: usize) -> bool {
        self.recs.get(i).is_some_and(|r| r.1)
    }

    /// The waiting threads, in order.
    pub fn waiting(&self) -> alloc::vec::Vec<Tid> {
        self.list
            .iter()
            .filter_map(|&i| self.recs.get(i).map(|r| r.0))
            .collect()
    }
}

impl Queue for VecQueue {
    type Id = usize;
    fn first(&self) -> Option<usize> {
        self.list.first().copied()
    }
    fn who(&self, id: usize) -> Tid {
        self.recs.get(id).map_or(0, |r| r.0)
    }
    fn link_back(&mut self, id: usize) {
        self.list.push(id);
    }
    fn unlink(&mut self, id: usize) {
        self.list.retain(|&x| x != id);
    }
    fn grant(&mut self, id: usize) {
        if let Some(r) = self.recs.get_mut(id) {
            r.1 = true;
        }
    }
    fn abolish(&mut self, id: usize) {
        if let Some(r) = self.recs.get_mut(id) {
            r.1 = true;
        }
    }
}
