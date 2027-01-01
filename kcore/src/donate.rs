//! The priority donation graph (SCHED-SMP-SPEC 4.8, task 7; TTB2, OD314, OD352): a **node and a lock per thread**, edges made and ended under two node locks
//! in ascending thread id, chains walked one node lock at a time (Linux's `rt_mutex_adjust_prio_chain`). Pure: it names no hardware and no kernel table; the
//! kernel gives it the thread records through [`Graph`], the host tests give it a map of their own ([`host::HostGraph`]).
//!
//! A thread has a *base* priority (its own attribute) and an *effective* priority: the maximum of its base and the effective priority of every thread
//! **donating** to it. A thread that blocks waiting for another (a `channel_call` waiting for its server, a lock waiter waiting for the owner, a thread held off
//! by a walk) lends its effective priority to that thread until the wait ends. A thread has at most one out-edge (it blocks on one thing) and any number of
//! in-edges.
//!
//! * **DN1** `eff(t) = max(base(t), eff(d) for every donor d of t)`, at every quiescent point (between the steps of a walk a thread's effective priority may lag
//!   its donors by one walk);
//! * **DN2** the graph is acyclic and no chain is longer than [`MAX_DONATION_DEPTH`] edges (the longest chain of donors below a thread, the edge, and the chain
//!   above, as the old graph counted it);
//! * **DN3** an edge exists only while its donor is in the wait that made it (the kernel's side: every wait exit revokes; a thread that leaves ends its out-edge and
//!   every in-edge before its record can go).
//!
//! **The node** ([`DonateNode`], behind the thread's own lock, class `PI`, instance the thread id): the base and effective priority, the thread's out-edge (where
//! it lends and for what), its `channel_call`'s number (DC1), and the **summary of its donors**: a count per priority and a count per height with a mask of the
//! non-empty ones, so the effective priority and the height are O(1) and no donor list is walked. Beside it [`Side`] holds what other threads read with no lock:
//! the effective priority and height (mirrors), the generation of the out-edge (bumped by every make and end), and what the thread last contributed to its
//! receiver (**owned by the receiver's lock**: only a holder of the receiver's lock changes it) with its links in the receiver's list of donors (owned the same way).
//!
//! **Making an edge: publish, then check** (`rt_mutex_adjust_prio_chain` detects a cycle during the walk after the waiter is enqueued): under the donor's and the
//! receiver's locks, ascending, the edge is written, the donor's contribution added to the receiver's summary; both are let go; then a walk from the receiver along
//! the out-edges, **one node lock at a time**, at most [`MAX_DONATION_DEPTH`] steps, carries the receiver's change up and looks for the donor (reaching it is a
//! cycle) and for a chain that is too long. On either, the maker takes its edge back (the two locks again, if the edge's generation is still the one it wrote) and
//! walks the change from the receiver; the operation goes on with no edge. A check **before** publishing would let three makers of A to B, B to C and C to A each
//! pass and publish a ring; with publish-then-check the maker whose publish is last sees the others' edges, so no ring survives to a quiescent point, and a
//! transient one is never walked for ever (every walk is bounded).
//!
//! **A walk** ([`Walk`]) holds one node lock at a time: from the node it left it knows the next node and the generation of the edge to it (read under the first
//! node's lock); it locks the next node, checks the generation is still the one it saw (else the edge ended or moved meanwhile, and whoever moved it walks its own
//! change: the walk stops), moves the previous node's contribution to the previous node's *current* priority and height, recomputes, and lets go. A walk that only
//! carries a change stops when a node's summary did not change; a check walk does not.
//!
//! Changes are told to a sink (the kernel applies each to the run queues) **after** the changed node's lock is let go, in walk order.
#![allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing
)] // INVARIANT: a priority is at most PRIO_MAX (the count arrays have one place for each) and a height below HEIGHTS (clamped); a slot looked up through `Graph::slot` is checked

use crate::futex::Key;
use crate::sched::{Prio, Tid, PRIO_MAX};
use crate::sync::{AtomicU64, AtomicU8, Ordering};
use alloc::string::String;
use alloc::vec::Vec;
use core::ops::DerefMut;

/// The longest chain of donations: a donor, then up to this many hops to the thread that finally runs.
pub const MAX_DONATION_DEPTH: usize = 8;

/// How many priorities a node counts donors at.
const PRIOS: usize = PRIO_MAX as usize + 1;
/// The heights a donor can have and still lend (a donor of height 7 makes its receiver 8; a thread of height 8 cannot lend).
const HEIGHTS: usize = MAX_DONATION_DEPTH;

/// A thread whose effective priority changed, and what it changed to (told to the sink after the thread's lock is let go; the kernel re-reads the current value).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub tid: Tid,
    pub eff: Prio,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DonateError {
    NoThread,
    /// The donation would close a cycle (a deadlock of blocked calls: their deadlines break it).
    Cycle,
    /// The chain would be longer than `MAX_DONATION_DEPTH`.
    TooDeep,
    /// `from` already lends to someone.
    AlreadyDonating,
}

/// What an edge is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The caller of a `channel_call` lends to the thread that read its request (DC1).
    Call,
    /// The waiter of a PI futex lends to its owner; the edge carries the futex's key: the owner's death finds the futexes it owned from its own donors.
    Pi(Key),
    /// A thread held off by a walk lends to the walker (OD284).
    Fence,
    /// A waiter of a hold (STR1, STR14: the append hold of a file's VMO, the seek hold of a stream) lends to the **hold's node** ([`HOLD_TAG`]): every waiter has this edge,
    /// and the node's effective priority is the best of the waiters' current ones (`kcore::hold`).
    Hold,
    /// A hold's node lends to the thread that has the hold (STR14, rule B): one edge a hold, whatever the number of waiters.
    HoldOwner,
}

/// The bit that marks an id as a **hold's node** and not a thread (STR14): no thread id has it (thread ids stop at `kcore::sched::MAX_TID`, 2^62 - 1). The other bits are the node's
/// own number: the kernel's (`klock::holdtab`) is a hart, a slot's generation and the slot's index, so an id that was retired finds nothing until its slot has been reused 2^19 times
/// (the generation wraps, and no id outlives its node by more than a walk's section: every edge to or from a node is ended before the node is retired). An id is never a node's address.
pub const HOLD_TAG: Tid = 1 << 63;

/// Is `id` a hold's node (and not a thread)?
pub const fn is_hold(id: Tid) -> bool {
    id & HOLD_TAG != 0
}

/// The id of the hold node numbered `n` (below 2^63).
pub const fn hold_id(n: u64) -> Tid {
    HOLD_TAG | (n & !HOLD_TAG)
}

/// A thread's one out-edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Out {
    pub to: Tid,
    pub kind: Kind,
}

/// A thread's donation node: **everything behind the thread's own lock**.
pub struct DonateNode {
    base: Prio,
    eff: Prio,
    /// The longest chain of donors below this thread (0: none): a donor's height plus one, the largest.
    h: u8,
    out: Option<Out>,
    /// The `channel_call` this thread is in (0: none; DC1): a server that reads one of its requests lends it the priority only while this is that request's
    /// call, checked in the hold that makes the edge, so a donation cannot outlive the call (`call_end` clears it and revokes).
    call: u64,
    /// How many calls this thread has begun: its next call's number (DC1, CALL2: a counter of the thread's own, in place of a global one; a number is never reused).
    calls: u64,
    /// The thread is leaving: no edge is made to or from it.
    gone: bool,
    /// The head of the list of donors (0: none), their links in their [`Side`].
    first_in: Tid,
    n_in: u32,
    /// Donors by their contribution: how many lend at each priority, and which counts are not zero.
    donors: [u32; PRIOS],
    mask: u64,
    /// Donors by their height, the same.
    hdonors: [u32; HEIGHTS],
    hmask: u8,
}

impl DonateNode {
    /// A node of a thread at base priority `base`, with no edges.
    pub const fn new(base: Prio) -> DonateNode {
        DonateNode {
            base,
            eff: base,
            h: 0,
            out: None,
            call: 0,
            calls: 0,
            gone: false,
            first_in: 0,
            n_in: 0,
            donors: [0; PRIOS],
            mask: 0,
            hdonors: [0; HEIGHTS],
            hmask: 0,
        }
    }

    pub fn base(&self) -> Prio {
        self.base
    }

    pub fn eff(&self) -> Prio {
        self.eff
    }

    pub fn out(&self) -> Option<Out> {
        self.out
    }

    /// How many threads lend to this one.
    pub fn in_edges(&self) -> u32 {
        self.n_in
    }

    /// The bytes of a node and its side (for the thread record's account).
    pub const fn bytes() -> usize {
        core::mem::size_of::<DonateNode>() + core::mem::size_of::<Side>()
    }

    fn add(&mut self, prio: Prio, h: u8) {
        let (p, h) = (prio as usize, (h as usize).min(HEIGHTS - 1));
        self.donors[p] = self.donors[p].saturating_add(1);
        self.mask |= 1 << p;
        self.hdonors[h] = self.hdonors[h].saturating_add(1);
        self.hmask |= 1 << h;
        self.n_in = self.n_in.saturating_add(1);
    }

    fn sub(&mut self, prio: Prio, h: u8) {
        let (p, h) = (prio as usize, (h as usize).min(HEIGHTS - 1));
        debug_assert!(
            self.donors[p] > 0 && self.hdonors[h] > 0 && self.n_in > 0,
            "a contribution taken back that was not there"
        );
        self.donors[p] = self.donors[p].saturating_sub(1);
        if self.donors[p] == 0 {
            self.mask &= !(1 << p);
        }
        self.hdonors[h] = self.hdonors[h].saturating_sub(1);
        if self.hdonors[h] == 0 {
            self.hmask &= !(1 << h);
        }
        self.n_in = self.n_in.saturating_sub(1);
    }

    /// A donor's contribution changes from `(op, oh)` to `(p, h)`.
    fn mv(&mut self, (op, oh): (Prio, u8), (p, h): (Prio, u8)) {
        let (op, p) = (op as usize, p as usize);
        let (oh, h) = (
            (oh as usize).min(HEIGHTS - 1),
            (h as usize).min(HEIGHTS - 1),
        );
        if op != p {
            debug_assert!(
                self.donors[op] > 0,
                "a priority contribution moved that was not there"
            );
            self.donors[op] = self.donors[op].saturating_sub(1);
            if self.donors[op] == 0 {
                self.mask &= !(1 << op);
            }
            self.donors[p] = self.donors[p].saturating_add(1);
            self.mask |= 1 << p;
        }
        if oh != h {
            debug_assert!(
                self.hdonors[oh] > 0,
                "a height contribution moved that was not there"
            );
            self.hdonors[oh] = self.hdonors[oh].saturating_sub(1);
            if self.hdonors[oh] == 0 {
                self.hmask &= !(1 << oh);
            }
            self.hdonors[h] = self.hdonors[h].saturating_add(1);
            self.hmask |= 1 << h;
        }
    }

    /// Derive the effective priority and the height from the base and the summary, and publish them in `side`'s mirrors. Whether each changed.
    fn recompute(&mut self, side: &Side) -> (bool, bool) {
        let top = if self.mask == 0 {
            0
        } else {
            (63 - self.mask.leading_zeros()) as Prio
        };
        let eff = self.base.max(top);
        let h = if self.hmask == 0 {
            0
        } else {
            (8 - self.hmask.leading_zeros()) as u8
        };
        let changed = (eff != self.eff, h != self.h);
        self.eff = eff;
        self.h = h;
        side.eff.store(eff, Ordering::Release);
        side.h.store(h, Ordering::Release);
        changed
    }

    fn next(&self, side: &Side) -> Option<(Tid, u64)> {
        self.out.map(|o| (o.to, side.gen.load(Ordering::Acquire)))
    }
}

/// What other threads read of a thread's node with no lock, and what the thread's receiver owns.
pub struct Side {
    /// Mirrors of the node's effective priority and height (stored under the node's lock).
    eff: AtomicU8,
    h: AtomicU8,
    /// The out-edge's generation: bumped, under the thread's lock, by every make and end of the edge. A walk that read it under the lock and finds it unchanged
    /// under the receiver's lock knows the edge is the same one.
    gen: AtomicU64,
    /// What this thread last contributed to its receiver (its effective priority and height then). **Owned by the receiver's lock.**
    out_prio: AtomicU8,
    out_h: AtomicU8,
    /// This thread's neighbours in its receiver's list of donors (0: none). **Owned by the receiver's lock.**
    prev_in: AtomicU64,
    next_in: AtomicU64,
}

impl Side {
    pub fn new(base: Prio) -> Side {
        Side {
            eff: AtomicU8::new(base),
            h: AtomicU8::new(0),
            gen: AtomicU64::new(0),
            out_prio: AtomicU8::new(0),
            out_h: AtomicU8::new(0),
            prev_in: AtomicU64::new(0),
            next_in: AtomicU64::new(0),
        }
    }

    /// The thread's effective priority (a mirror: no lock).
    pub fn eff(&self) -> Prio {
        self.eff.load(Ordering::Acquire)
    }

    fn contribution(&self) -> (Prio, u8) {
        (
            self.out_prio.load(Ordering::Relaxed),
            self.out_h.load(Ordering::Relaxed),
        )
    }

    fn set_contribution(&self, (p, h): (Prio, u8)) {
        self.out_prio.store(p, Ordering::Relaxed);
        self.out_h.store(h, Ordering::Relaxed);
    }

    fn bump(&self) -> u64 {
        let g = self.gen.load(Ordering::Relaxed).wrapping_add(1);
        self.gen.store(g, Ordering::Release);
        g
    }
}

/// A thread's node lock: the kernel's is a `klock::Spin` of class `PI` (instance the thread id), the host tests' a mutex.
pub trait NodeMutex {
    type Guard<'a>: DerefMut<Target = DonateNode>
    where
        Self: 'a;
    fn lock(&self) -> Self::Guard<'_>;
    /// The lock belongs to thread `tid` (its instance, for the order check), set before the record is published.
    fn set_instance(&mut self, tid: Tid);
}

/// One thread's node and its lock-free side.
pub struct Slot<M: NodeMutex> {
    pub node: M,
    pub side: Side,
}

impl<M: NodeMutex> Slot<M> {
    pub fn new(node: M, base: Prio) -> Slot<M> {
        Slot {
            node,
            side: Side::new(base),
        }
    }
}

/// The thread records, as the graph reaches them: a lookup that takes no lock. The reference lives as long as the graph value (the kernel's holds the epoch
/// section that keeps the records whole).
///
/// An id with [`HOLD_TAG`] is a hold's node (STR14): it is found only through the table of hold nodes, by a **validated lookup** (the number is looked up under the epoch; an id
/// is never a node's address), so an id that was never made, or was retired, finds nothing. The thread table never answers for a tagged id.
pub trait Graph {
    type M: NodeMutex;
    fn slot(&self, tid: Tid) -> Option<&Slot<Self::M>>;
}

/// Thread `tid`'s effective priority, read with no lock.
pub fn eff<G: Graph>(g: &G, tid: Tid) -> Option<Prio> {
    g.slot(tid).map(|s| s.side.eff())
}

type Guard<'a, G> = <<G as Graph>::M as NodeMutex>::Guard<'a>;

/// Two nodes locked, the lower thread id first (the order's "two at once, ascending"). The guards are let go in the reverse of the order they were taken
/// (a guard's drop restores the interrupt state it saved, so letting go out of order would enable interrupts under the lock still held): `hi` is declared
/// before `lo`, and a struct's fields drop in declaration order. `a` and `b` are different.
struct Pair<'a, G: Graph> {
    /// The guard taken second, and the one taken first.
    hi: Guard<'a, G>,
    lo: Guard<'a, G>,
    sa: &'a Slot<G::M>,
    sb: &'a Slot<G::M>,
    /// The caller's first node was taken first.
    a_first: bool,
}

impl<G: Graph> Pair<'_, G> {
    /// The two nodes, in the caller's order.
    fn nodes(&mut self) -> (&mut DonateNode, &mut DonateNode) {
        let (lo, hi) = (&mut *self.lo, &mut *self.hi);
        if self.a_first {
            (lo, hi)
        } else {
            (hi, lo)
        }
    }
}

fn lock_pair<G: Graph>(g: &G, a: Tid, b: Tid) -> Option<Pair<'_, G>> {
    debug_assert!(a != b);
    // (STR14: an edge always has a thread at one end, so two hold nodes are never locked together; a hold node's id is above every thread's, so the thread is locked first)
    debug_assert!(
        !(is_hold(a) && is_hold(b)),
        "an edge between two hold nodes"
    );
    let (sa, sb) = (g.slot(a)?, g.slot(b)?);
    // (the negative control `fault-donate-pair-unordered` takes them in the caller's order: two makers in opposite directions then deadlock)
    #[cfg(not(feature = "fault-donate-pair-unordered"))]
    let a_first = a < b;
    #[cfg(feature = "fault-donate-pair-unordered")]
    let a_first = true;
    let (lo, hi) = if a_first {
        let ga = sa.node.lock();
        let gb = sb.node.lock();
        (ga, gb)
    } else {
        let gb = sb.node.lock();
        let ga = sa.node.lock();
        (gb, ga)
    };
    Some(Pair {
        hi,
        lo,
        sa,
        sb,
        a_first,
    })
}

/// A hold node's edge is made or ended: its generation moves with it, so a walk that read the old edge stops (STR14). The negative control `fault-hold-node-stale-retarget` leaves
/// the generation where it was for a hold node's edges (a hand-over that moves the node's edge in place), so a walk in flight carries on into the old holder.
fn bump_edge(fs: &Side, from: Tid) {
    #[cfg(feature = "fault-hold-node-stale-retarget")]
    if is_hold(from) {
        return;
    }
    let _ = from;
    fs.bump();
}

/// What making or ending an edge left to do: the receiver's change, and where its own chain goes on.
struct Ended {
    to: Tid,
    eff: Prio,
    changed: (bool, bool),
    next: Option<(Tid, u64)>,
}

/// Write the edge `from -> to` (the guards of both held, `from` has no out-edge): the donor's contribution joins the receiver's summary, and the donor is put at
/// the head of the receiver's list of donors.
fn link<G: Graph>(
    g: &G,
    (from, to): (Tid, Tid),
    kind: Kind,
    (f, fs): (&mut DonateNode, &Side),
    (t, ts): (&mut DonateNode, &Side),
) -> Ended {
    f.out = Some(Out { to, kind });
    bump_edge(fs, from);
    fs.set_contribution((f.eff, f.h));
    t.add(f.eff, f.h);
    let head = t.first_in;
    if head != 0 {
        if let Some(h) = g.slot(head) {
            h.side.prev_in.store(from, Ordering::Relaxed);
        }
    }
    fs.next_in.store(head, Ordering::Relaxed);
    fs.prev_in.store(0, Ordering::Relaxed);
    t.first_in = from;
    let changed = t.recompute(ts);
    Ended {
        to,
        eff: t.eff,
        changed,
        next: t.next(ts),
    }
}

/// End the edge `from -> to` (the guards of both held, `from`'s edge is to `to`): the contribution leaves the receiver's summary, the donor leaves its list.
fn unlink<G: Graph>(
    g: &G,
    from: Tid,
    to: Tid,
    (f, fs): (&mut DonateNode, &Side),
    (t, ts): (&mut DonateNode, &Side),
) -> Ended {
    f.out = None;
    bump_edge(fs, from);
    let (p, h) = fs.contribution();
    t.sub(p, h);
    let (prev, next) = (
        fs.prev_in.swap(0, Ordering::Relaxed),
        fs.next_in.swap(0, Ordering::Relaxed),
    );
    if prev == 0 {
        debug_assert!(
            t.first_in == from,
            "a donor at the head of the list is the head"
        );
        t.first_in = next;
    } else if let Some(p) = g.slot(prev) {
        p.side.next_in.store(next, Ordering::Relaxed);
    }
    if next != 0 {
        if let Some(n) = g.slot(next) {
            n.side.prev_in.store(prev, Ordering::Relaxed);
        }
    }
    let changed = t.recompute(ts);
    Ended {
        to,
        eff: t.eff,
        changed,
        next: t.next(ts),
    }
}

/// A walk's result on one step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Another step follows.
    More,
    Done,
    /// A check walk reached the donor.
    Cycle,
    /// A check walk would pass its budget.
    TooDeep,
}

/// A walk along the out-edges from a node whose summary changed (or, for a check, from an edge just published), **one node lock at a time**.
#[derive(Clone, Copy, Debug)]
pub struct Walk {
    /// The node last left, and where it lends (a thread and the generation of that edge, read under its lock).
    at: Tid,
    next: Option<(Tid, u64)>,
    /// A check walk: the donor of the edge made; reaching it is a cycle. Its walk never stops early.
    mark: Option<Tid>,
    /// A check walk: how many more edges it may follow; past it the walk goes on (a cycle is refused as a cycle, as the old graph said) with `over` set.
    budget: u8,
    over: bool,
    /// The steps made (every walk is bounded).
    steps: u8,
}

impl Walk {
    const fn none() -> Walk {
        Walk {
            at: 0,
            next: None,
            mark: None,
            budget: 0,
            over: false,
            steps: 0,
        }
    }

    /// A walk that carries a change from `at`, whose out-edge is `next`.
    fn carry(at: Tid, next: Option<(Tid, u64)>) -> Walk {
        Walk {
            at,
            next,
            ..Walk::none()
        }
    }

    pub fn is_done(&self) -> bool {
        self.next.is_none()
    }

    /// One step: lock the next node, check the edge to it is the one seen, move the previous node's contribution to its current value, recompute, let go, and
    /// tell the sink if the effective priority changed.
    pub fn step<G: Graph>(&mut self, g: &G, sink: &mut dyn FnMut(Change)) -> Step {
        let Some((t, gen)) = self.next else {
            return Step::Done;
        };
        if self.mark == Some(t) {
            self.next = None;
            return Step::Cycle;
        }
        if self.mark.is_some() {
            if self.budget == 0 {
                self.over = true;
            } else {
                self.budget -= 1;
            }
            if self.steps as usize >= 2 * MAX_DONATION_DEPTH {
                // (a longer chain than any quiescent one: a ring in the making; refused)
                self.next = None;
                return Step::TooDeep;
            }
        } else if self.steps as usize >= MAX_DONATION_DEPTH {
            // (a longer chain exists only between a publish and the take-back of a ring: whoever takes it back walks the change)
            self.next = None;
            return Step::Done;
        }
        self.steps = self.steps.saturating_add(1);
        let (Some(src), Some(dst)) = (g.slot(self.at), g.slot(t)) else {
            self.next = None;
            return self.end();
        };
        let mut n = dst.node.lock();
        // (the edge is the one this walk saw: the receiver's lock is held, and an edge ends and is made only under it. The negative control does not look)
        #[cfg(not(feature = "fault-donate-no-revalidate"))]
        if src.side.gen.load(Ordering::Acquire) != gen || n.gone {
            drop(n);
            self.next = None;
            return self.end();
        }
        #[cfg(feature = "fault-donate-no-revalidate")]
        let _ = gen;
        let (p, h) = (src.side.eff(), src.side.h.load(Ordering::Acquire));
        let before = src.side.contribution();
        if before != (p, h) {
            n.mv(before, (p, h));
            src.side.set_contribution((p, h));
        }
        let changed = n.recompute(&dst.side);
        let next = n.next(&dst.side);
        let eff = n.eff;
        drop(n);
        if changed.0 {
            sink(Change { tid: t, eff });
        }
        self.at = t;
        self.next = if self.mark.is_none() && changed == (false, false) {
            None
        } else {
            next
        };
        if self.next.is_none() {
            self.end()
        } else {
            Step::More
        }
    }

    /// The walk is over: a check walk that went past its budget has found the chain too long.
    fn end(&self) -> Step {
        if self.mark.is_some() && self.over {
            Step::TooDeep
        } else {
            Step::Done
        }
    }

    /// Run the walk to its end (a check walk's refusal is the caller's: use [`Make`]).
    pub fn run<G: Graph>(mut self, g: &G, sink: &mut dyn FnMut(Change)) {
        while self.step(g, sink) == Step::More {}
    }
}

/// Tell the sink the receiver's change and give the walk that carries it, after the receiver's lock is let go.
fn carry_ended(e: &Ended, sink: &mut dyn FnMut(Change)) -> Walk {
    if e.changed.0 {
        sink(Change {
            tid: e.to,
            eff: e.eff,
        });
    }
    if e.changed != (false, false) {
        Walk::carry(e.to, e.next)
    } else {
        Walk::none()
    }
}

/// An edge being made: published, and its check walk under way (step by step for the models, [`Make::run`] to the end).
pub struct Make {
    from: Tid,
    to: Tid,
    /// The generation the maker wrote: the take-back acts only on it.
    gen: u64,
    walk: Walk,
    /// The refusal, once the check found one: the walk is then the take-back's change.
    refused: Option<DonateError>,
}

impl Make {
    fn finished() -> Make {
        Make {
            from: 0,
            to: 0,
            gen: 0,
            walk: Walk::none(),
            refused: None,
        }
    }

    /// One step of the check (or of the take-back's walk): `None` while it goes on, the end of the operation when it is over.
    pub fn step<G: Graph>(
        &mut self,
        g: &G,
        sink: &mut dyn FnMut(Change),
    ) -> Option<Result<(), DonateError>> {
        let err = match self.walk.step(g, sink) {
            Step::More => return None,
            Step::Done => return Some(self.refused.map_or(Ok(()), Err)),
            Step::Cycle => DonateError::Cycle,
            Step::TooDeep => DonateError::TooDeep,
        };
        // the check refused the edge: take it back (only a check walk says so)
        self.refused = Some(err);
        self.walk = take_back(g, (self.from, self.to), self.gen, sink);
        if self.walk.is_done() {
            Some(Err(err))
        } else {
            None
        }
    }

    pub fn run<G: Graph>(mut self, g: &G, sink: &mut dyn FnMut(Change)) -> Result<(), DonateError> {
        loop {
            if let Some(r) = self.step(g, sink) {
                return r;
            }
        }
    }
}

/// The maker takes its refused edge back: the two locks again, and only if the edge's generation is still the one it wrote (else its owner ended it already);
/// the change at the receiver is walked.
fn take_back<G: Graph>(
    g: &G,
    (from, to): (Tid, Tid),
    gen: u64,
    sink: &mut dyn FnMut(Change),
) -> Walk {
    let Some(mut p) = lock_pair(g, from, to) else {
        // (the receiver is gone: its death took the in-edges; only the donor's own record is left to correct)
        if let Some(s) = g.slot(from) {
            let mut f = s.node.lock();
            if s.side.gen.load(Ordering::Acquire) == gen && f.out.is_some_and(|o| o.to == to) {
                f.out = None;
                s.side.bump();
            }
        }
        return Walk::none();
    };
    let (sa, sb) = (p.sa, p.sb);
    let (a, b) = p.nodes();
    if sa.side.gen.load(Ordering::Acquire) != gen || a.out.is_none_or(|o| o.to != to) {
        return Walk::none();
    }
    let e = unlink(g, from, to, (a, &sa.side), (b, &sb.side));
    drop(p);
    carry_ended(&e, sink)
}

/// Make the edge `from -> to` of kind `kind` and begin its check (`call`: the edge is for that `channel_call` of `from` only, DC1: `Some(0)` or a number that is
/// not `from`'s now makes none, and the result is a finished operation). Nothing is held when this returns.
pub fn publish<G: Graph>(
    g: &G,
    (from, to): (Tid, Tid),
    kind: Kind,
    call: Option<u64>,
    sink: &mut dyn FnMut(Change),
) -> Result<Make, DonateError> {
    if from == to {
        return Err(refuse_self(g, from));
    }
    #[cfg(feature = "fault-donate-check-first")]
    {
        // (the negative control: the check before the edge, as a lock per chain would do it: three makers of A to B, B to C and C to A each pass)
        let start = g.slot(to).and_then(|s| s.node.lock().next(&s.side));
        let mut w = Walk::carry(to, start);
        w.mark = Some(from);
        w.budget = 8;
        loop {
            match w.step(g, &mut |_| {}) {
                Step::More => {}
                Step::Done => break,
                Step::Cycle => return Err(DonateError::Cycle),
                Step::TooDeep => return Err(DonateError::TooDeep),
            }
        }
    }
    match publish_locked(g, (from, to), kind, call) {
        Err(e) => Err(e),
        Ok(Locked::Made(m)) => {
            if let Some(c) = m.told {
                sink(c);
            }
            #[cfg_attr(feature = "fault-donate-check-first", allow(unused_mut))]
            let mut walk = Walk::carry(to, m.next);
            // (the negative control checked before and publishes unchecked)
            #[cfg(not(feature = "fault-donate-check-first"))]
            {
                walk.mark = Some(from);
                walk.budget = m.budget;
            }
            Ok(Make {
                from,
                to,
                gen: m.gen,
                walk,
                refused: None,
            })
        }
        Ok(Locked::NoEdge) => Ok(Make::finished()),
        Ok(Locked::Probe(start)) => Err(probe_cycle(g, from, to, start)),
    }
}

/// A thread lending to itself: the refusals in the order of the others (it has no node, it is leaving, it lends already, else a cycle), with one lock.
#[inline(never)]
fn refuse_self<G: Graph>(g: &G, from: Tid) -> DonateError {
    let Some(s) = g.slot(from) else {
        return DonateError::NoThread;
    };
    let n = s.node.lock();
    if n.gone {
        DonateError::NoThread
    } else if n.out.is_some() {
        DonateError::AlreadyDonating
    } else {
        DonateError::Cycle
    }
}

/// An edge made: the generation it was written at, where the receiver lends (the check's start), how many edges the check may follow, and the receiver's change
/// to tell the sink.
#[derive(Clone, Copy)]
struct Made {
    gen: u64,
    next: Option<(Tid, u64)>,
    told: Option<Change>,
    #[cfg_attr(feature = "fault-donate-check-first", allow(dead_code))]
    budget: u8,
}

/// What [`publish_locked`] did.
enum Locked {
    /// The edge was made.
    Made(Made),
    /// A call that is over: no edge, no error.
    NoEdge,
    /// The donor has the longest chain below it and cannot lend: where `to` lends, for the probe that tells a cycle from a chain too long.
    Probe(Option<(Tid, u64)>),
}

/// The part of [`publish`] under the two locks: the refusals, and the edge written. (Its own frame: the pair of guards lives here.)
#[inline(never)]
fn publish_locked<G: Graph>(
    g: &G,
    (from, to): (Tid, Tid),
    kind: Kind,
    call: Option<u64>,
) -> Result<Locked, DonateError> {
    let Some(mut p) = lock_pair(g, from, to) else {
        return Err(DonateError::NoThread);
    };
    let (sa, sb) = (p.sa, p.sb);
    let (a, b) = p.nodes();
    if a.gone || b.gone {
        return Err(DonateError::NoThread);
    }
    if let Some(c) = call {
        if c == 0 || a.call != c {
            return Ok(Locked::NoEdge);
        }
    }
    if a.out.is_some() {
        return Err(DonateError::AlreadyDonating);
    }
    if a.h as usize >= MAX_DONATION_DEPTH {
        // (no edge from a thread with eight below it: a cycle through `to` is still a cycle, found without making the edge)
        return Ok(Locked::Probe(b.next(&sb.side)));
    }
    let budget = (MAX_DONATION_DEPTH - 1 - a.h as usize) as u8;
    let e = link(g, (from, to), kind, (a, &sa.side), (b, &sb.side));
    let gen = sa.side.gen.load(Ordering::Relaxed);
    drop(p);
    let told = e.changed.0.then_some(Change {
        tid: to,
        eff: e.eff,
    });
    Ok(Locked::Made(Made {
        gen,
        next: e.next,
        told,
        budget,
    }))
}

/// A thread with the longest chain below it cannot lend: the refusal is a cycle if the chain above `to` reaches `from`, else a chain too long. `start` is where
/// `to` lends. Nothing is held.
#[inline(never)]
fn probe_cycle<G: Graph>(g: &G, from: Tid, to: Tid, start: Option<(Tid, u64)>) -> DonateError {
    let mut w = Walk::carry(to, start);
    w.mark = Some(from);
    w.budget = MAX_DONATION_DEPTH as u8;
    loop {
        match w.step(g, &mut |_| {}) {
            Step::More => {}
            Step::Cycle => return DonateError::Cycle,
            Step::Done | Step::TooDeep => return DonateError::TooDeep,
        }
    }
}

/// `from` (which is about to block on `to`) lends its effective priority to `to` until [`revoke`]: [`publish`] and the check to its end.
pub fn donate<G: Graph>(
    g: &G,
    (from, to): (Tid, Tid),
    kind: Kind,
    sink: &mut dyn FnMut(Change),
) -> Result<(), DonateError> {
    publish(g, (from, to), kind, None, sink)?.run(g, sink)
}

/// `from` lends to `to` only if it is still in call `call` (DC1: the reader of a request lends from its caller while that call lasts). Nothing changes for a
/// call that has ended: `Ok` (a thread that is gone: `NoThread`).
pub fn donate_for_call<G: Graph>(
    g: &G,
    (from, call): (Tid, u64),
    to: Tid,
    sink: &mut dyn FnMut(Change),
) -> Result<(), DonateError> {
    // (the negative control `fault-donate-no-callcheck`: the lend made without looking at the call record; a read that lends after the caller's call ended
    // then leaves an edge no call owns)
    let call = (!cfg!(feature = "fault-donate-no-callcheck")).then_some(call);
    publish(g, (from, to), Kind::Call, call, sink)?.run(g, sink)
}

/// End `from`'s out-edge if `want` says it is the one to end (its target and kind): both locks, ascending, the edge looked at again under them (it may have ended
/// or moved since the first look); the receiver's change is carried. The edge ended, if one was, and the walk that carries the change, for the caller to run or
/// step.
pub fn revoke_begin<G: Graph>(
    g: &G,
    from: Tid,
    want: impl Fn(&Out) -> bool,
    sink: &mut dyn FnMut(Change),
) -> (Option<Out>, Walk) {
    revoke_begin_in(g, from, want, None, sink)
}

/// [`revoke_begin`], ending the edge only while `from` is still in call `only` (`Some`), checked in the same hold of its node as the look at the edge: a call that
/// ended and a later one begun in between is not this one's to end (CALL2).
fn revoke_begin_in<G: Graph>(
    g: &G,
    from: Tid,
    want: impl Fn(&Out) -> bool,
    only: Option<u64>,
    sink: &mut dyn FnMut(Change),
) -> (Option<Out>, Walk) {
    loop {
        let Some(fs) = g.slot(from) else {
            return (None, Walk::none());
        };
        // (the first look, under the donor's own lock alone: nothing to end is the common case of a call's end)
        let Some((out, gen)) = first_look(fs, &want, only) else {
            return (None, Walk::none());
        };
        match unlink_locked(g, from, out.to, gen) {
            Some(Some(e)) => return (Some(out), carry_ended(&e, sink)),
            Some(None) => continue, // (the edge changed between the looks: look again)
            None => {
                // (the receiver's record is gone: the donor's own side is all there is to correct)
                if unlink_donor_only(fs, gen) {
                    return (Some(out), Walk::none());
                }
            }
        }
    }
}

/// The receiver of `fs`'s edge (generation `gen`) is gone: the donor's side ends it, if the edge is still the one looked at (`true`). A frame of its own (KT13).
#[inline(never)]
fn unlink_donor_only<M: NodeMutex>(fs: &Slot<M>, gen: u64) -> bool {
    let mut f = fs.node.lock();
    if fs.side.gen.load(Ordering::Acquire) == gen {
        f.out = None;
        fs.side.bump();
        return true;
    }
    false
}

/// The out-edge of a node and its generation, if `want` says it is the one to end (a look under the node's own lock alone).
#[inline(never)]
fn first_look<M: NodeMutex>(
    s: &Slot<M>,
    want: &impl Fn(&Out) -> bool,
    only: Option<u64>,
) -> Option<(Out, u64)> {
    let n = s.node.lock();
    if only.is_some_and(|c| n.call != c) {
        return None;
    }
    n.out
        .filter(|o| want(o))
        .map(|o| (o, s.side.gen.load(Ordering::Acquire)))
}

/// End `from`'s edge to `to` (generation `gen`) under the two locks: `None` if a thread has no node, `Some(None)` if the edge is not the one of `gen` any
/// more. (Its own frame: the pair of guards lives here.)
#[inline(never)]
fn unlink_locked<G: Graph>(g: &G, from: Tid, to: Tid, gen: u64) -> Option<Option<Ended>> {
    let mut p = lock_pair(g, from, to)?;
    let (sa, sb) = (p.sa, p.sb);
    if sa.side.gen.load(Ordering::Acquire) != gen {
        return Some(None);
    }
    let (a, b) = p.nodes();
    Some(Some(unlink(g, from, to, (a, &sa.side), (b, &sb.side))))
}

/// [`revoke_begin`] to the end of the walk.
pub fn revoke_edge<G: Graph>(
    g: &G,
    from: Tid,
    want: impl Fn(&Out) -> bool,
    sink: &mut dyn FnMut(Change),
) -> Option<Out> {
    let (out, w) = revoke_begin(g, from, want, sink);
    w.run(g, sink);
    out
}

/// End `from`'s donation (its wait ended): whatever it lifted drops back.
pub fn revoke<G: Graph>(g: &G, from: Tid, sink: &mut dyn FnMut(Change)) {
    revoke_edge(g, from, |_| true, sink);
}

/// End `from`'s donation if it lends to `to` (a lend of its to anyone else is left alone). Whether there was one.
pub fn revoke_to<G: Graph>(g: &G, from: Tid, to: Tid, sink: &mut dyn FnMut(Change)) -> bool {
    revoke_edge(g, from, |o| o.to == to, sink).is_some()
}

/// `tid` is in call `call` (DC1; 0 ends it with no revoke: see [`call_end`]). A thread not in the graph is not recorded.
pub fn call_begin<G: Graph>(g: &G, tid: Tid, call: u64) {
    if let Some(s) = g.slot(tid) {
        s.node.lock().call = call;
    }
}

/// `tid` begins a call: its number is the thread's next (a counter of its own node, CALL2), which it is in from now on. The number (0 for a thread not in the
/// graph: it is in no call that a read could lend for).
pub fn call_next<G: Graph>(g: &G, tid: Tid) -> u64 {
    let Some(s) = g.slot(tid) else { return 0 };
    let mut n = s.node.lock();
    n.calls = n.calls.saturating_add(1);
    n.call = n.calls;
    n.call
}

/// The reply to `tid`'s call `call` was staged (CALL2): what the call's reader lent goes back, if `tid` is still in that call (a call that ended already has had
/// its lend revoked, and the thread may be in a later one, whose lend is not this reply's to end).
pub fn call_replied<G: Graph>(g: &G, (tid, call): (Tid, u64), sink: &mut dyn FnMut(Change)) {
    let (_, w) = revoke_begin_in(g, tid, |o| o.kind == Kind::Call, Some(call), sink);
    w.run(g, sink);
}

/// `tid`'s call ended (DC1): it is in none, and whatever it lent goes back.
pub fn call_end<G: Graph>(g: &G, tid: Tid, sink: &mut dyn FnMut(Change)) {
    if let Some(s) = g.slot(tid) {
        s.node.lock().call = 0;
    }
    revoke(g, tid, sink);
}

/// A thread's base priority changes: its effective priority is the larger of the new base and what is donated to it, and the change is walked.
pub fn set_base_begin<G: Graph>(g: &G, tid: Tid, base: Prio, sink: &mut dyn FnMut(Change)) -> Walk {
    let Some(s) = g.slot(tid) else {
        return Walk::none();
    };
    let mut n = s.node.lock();
    n.base = base;
    let changed = n.recompute(&s.side);
    let (eff, next) = (n.eff, n.next(&s.side));
    drop(n);
    if changed.0 {
        sink(Change { tid, eff });
        Walk::carry(tid, next)
    } else {
        Walk::none()
    }
}

/// [`set_base_begin`] to the end of the walk.
pub fn set_base<G: Graph>(g: &G, tid: Tid, base: Prio, sink: &mut dyn FnMut(Change)) {
    set_base_begin(g, tid, base, sink).run(g, sink);
}

/// Thread `tid` is leaving: no edge is made to or from it from now on.
pub fn leaving<G: Graph>(g: &G, tid: Tid) {
    if let Some(s) = g.slot(tid) {
        s.node.lock().gone = true;
    }
}

/// A donor of `tid` and what it lends for (the head of its list), or none. The donor's own look is under its lock alone, so a donor that left meanwhile is
/// not found: the head moved, and the look goes again.
pub fn first_donor<G: Graph>(g: &G, tid: Tid) -> Option<(Tid, Kind)> {
    loop {
        let head = g.slot(tid)?.node.lock().first_in;
        if head == 0 {
            return None;
        }
        let d = g.slot(head)?;
        if let Some(o) = d.node.lock().out.filter(|o| o.to == tid) {
            return Some((head, o.kind));
        }
        // (it left between the two looks: the head has moved)
    }
}

/// Thread `tid` has gone: the donations it made and received lapse (a PI futex's donors are handled by the caller first, one at a time, with
/// [`first_donor`]). The node is left with no edge in or out (DN3), and none is made to or from it again.
pub fn gone<G: Graph>(g: &G, tid: Tid, sink: &mut dyn FnMut(Change)) {
    leaving(g, tid);
    revoke(g, tid, sink);
    while let Some((d, _)) = first_donor(g, tid) {
        revoke_to(g, d, tid, sink);
    }
}

/// The out-edge of `from`, if any (a look under its lock: a test's or a check's, not a path's).
pub fn target<G: Graph>(g: &G, from: Tid) -> Option<Tid> {
    g.slot(from)?.node.lock().out.map(|o| o.to)
}

/// The out-edge of `from`.
pub fn out_of<G: Graph>(g: &G, from: Tid) -> Option<Out> {
    g.slot(from)?.node.lock().out
}

/// The platform's graph for the host tests (the models, the loom and shuttle runs, the fence and PI futex suites): a map of nodes behind standard mutexes (the
/// checkers' under `--cfg loom` and `--cfg shuttle`). Nodes are added before the threads that use them start; there is no removal (a thread leaves with [`gone`]).
#[cfg(feature = "std-cells")]
pub mod host {
    extern crate std;
    use super::{DonateNode, Graph, NodeMutex, Slot};
    use crate::sched::{Prio, Tid};
    use alloc::boxed::Box;
    use alloc::collections::BTreeMap;
    use alloc::vec::Vec;

    #[cfg(loom)]
    use loom::sync::{Mutex, MutexGuard};
    #[cfg(shuttle)]
    use shuttle::sync::{Mutex, MutexGuard};
    #[cfg(not(any(loom, shuttle)))]
    use std::sync::{Mutex, MutexGuard};

    /// A node's mutex, with a count of the times it was taken (the tests' measure of work).
    pub struct HostMutex(Mutex<DonateNode>, core::sync::atomic::AtomicU64);

    impl NodeMutex for HostMutex {
        type Guard<'a> = MutexGuard<'a, DonateNode>;
        #[allow(clippy::unwrap_used)] // INVARIANT: host tests only; a poisoned lock is a test that already failed
        fn lock(&self) -> MutexGuard<'_, DonateNode> {
            self.1.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            self.0.lock().unwrap()
        }
        fn set_instance(&mut self, _tid: Tid) {}
    }

    /// One place of the host graph's table of hold nodes: the generation its next node gets, and the node (a retired node's memory is leaked, not freed: a walk in flight may
    /// stand on it, as the kernel's epoch keeps a retired node whole).
    #[derive(Default)]
    struct HostHold {
        gen: u32,
        node: Option<&'static Slot<HostMutex>>,
    }

    /// The table of hold nodes (index and generation in the id, as the kernel's: a lookup looks at one place, whatever the number of nodes).
    #[derive(Default)]
    struct HostHolds {
        places: Vec<HostHold>,
        free: Vec<usize>,
    }

    /// The nodes of some threads, and of the hold nodes made (and not retired) so far.
    #[derive(Default)]
    pub struct HostGraph {
        slots: BTreeMap<Tid, Box<Slot<HostMutex>>>,
        /// The hold nodes (STR14), found by an index and a generation in the id: made and retired while the graph is shared (`&self`), so behind a std mutex that only the
        /// table lookup takes. An id of a retired node finds nothing, and is not given again (the generation moves on).
        holds: std::sync::Mutex<HostHolds>,
        made: core::sync::atomic::AtomicU64,
        /// Places looked at by lookups of hold nodes (the test's count of a lookup's work).
        probes: core::sync::atomic::AtomicU64,
        lookups: core::sync::atomic::AtomicU64,
    }

    /// The id (tagged) of the node at `index` with generation `gen`.
    fn host_hold_id(index: usize, gen: u32) -> Tid {
        super::hold_id((u64::from(gen) << 32) | index as u64)
    }

    impl HostGraph {
        pub fn new() -> HostGraph {
            HostGraph::default()
        }

        /// A thread at base priority `base` joins (before any thread uses the graph).
        #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the host tests' graph)
        pub fn add(&mut self, tid: Tid, base: Prio) {
            self.slots.insert(
                tid,
                Box::new(Slot::new(
                    HostMutex(Mutex::new(DonateNode::new(base)), Default::default()),
                    base,
                )),
            );
        }

        /// A new hold node (STR14): its id. May be called while the graph is shared.
        #[allow(clippy::expect_used)] // INVARIANT: host tests only; the heap has room
        pub fn make_hold(&self) -> Tid {
            self.try_make_hold().expect("room for a hold node")
        }

        /// [`HostGraph::make_hold`] with every allocation fallible (`None`: no memory, nothing made), for the tests that fail each allocation in turn.
        #[allow(clippy::unwrap_used)] // INVARIANT: host tests only; a poisoned lock is a test that already failed
        #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (a host test's graph: a slot is built on the stack, then moved to the heap)
        pub fn try_make_hold(&self) -> Option<Tid> {
            let mut one: Vec<Slot<HostMutex>> = Vec::new();
            one.try_reserve_exact(1).ok()?;
            one.push(Slot::new(
                HostMutex(Mutex::new(DonateNode::new(0)), Default::default()),
                0,
            ));
            let mut h = self.holds.lock().unwrap();
            let index = match h.free.pop() {
                Some(i) => i,
                None => {
                    h.places.try_reserve(1).ok()?;
                    h.places.push(HostHold::default());
                    h.places.len().saturating_sub(1)
                }
            };
            let node: &'static Slot<HostMutex> = &Box::leak(one.into_boxed_slice())[0];
            let place = h.places.get_mut(index)?;
            place.node = Some(node);
            let id = host_hold_id(index, place.gen);
            self.made
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            Some(id)
        }

        /// The hold node `id` is retired: it is found no more, and its place's generation moves on.
        #[allow(clippy::unwrap_used)] // INVARIANT: host tests only
        pub fn retire_hold(&self, id: Tid) {
            let mut h = self.holds.lock().unwrap();
            let raw = id & !super::HOLD_TAG;
            let (index, gen) = (raw as u32 as usize, (raw >> 32) as u32);
            let Some(place) = h.places.get_mut(index) else {
                return;
            };
            if place.gen != gen || place.node.is_none() {
                return;
            }
            place.node = None;
            place.gen = place.gen.wrapping_add(1);
            if h.free.try_reserve(1).is_ok() {
                h.free.push(index);
            }
        }

        /// How many hold nodes are live (made and not retired).
        #[allow(clippy::unwrap_used)] // INVARIANT: host tests only
        pub fn live_holds(&self) -> usize {
            self.holds
                .lock()
                .unwrap()
                .places
                .iter()
                .filter(|p| p.node.is_some())
                .count()
        }

        /// How many hold nodes have been made.
        pub fn holds_made(&self) -> u64 {
            self.made.load(core::sync::atomic::Ordering::Relaxed)
        }

        /// The places a lookup of a hold node looked at, and how many lookups there were: the work of a lookup is one place, whatever the number of nodes.
        pub fn hold_lookups(&self) -> (u64, u64) {
            (
                self.probes.load(core::sync::atomic::Ordering::Relaxed),
                self.lookups.load(core::sync::atomic::Ordering::Relaxed),
            )
        }

        /// How many times any node's lock has been taken (hold nodes' too).
        #[allow(clippy::unwrap_used)] // INVARIANT: host tests only
        pub fn takes(&self) -> u64 {
            self.slots
                .values()
                .map(|s| s.node.1.load(core::sync::atomic::Ordering::Relaxed))
                .chain(
                    self.holds
                        .lock()
                        .unwrap()
                        .places
                        .iter()
                        .filter_map(|p| p.node)
                        .map(|s| s.node.1.load(core::sync::atomic::Ordering::Relaxed)),
                )
                .sum()
        }

        /// How many times thread or hold node `id`'s lock has been taken.
        pub fn takes_of(&self, id: Tid) -> u64 {
            self.slot(id)
                .map_or(0, |s| s.node.1.load(core::sync::atomic::Ordering::Relaxed))
        }

        /// Every thread's id and every live hold node's.
        #[allow(clippy::unwrap_used)] // INVARIANT: host tests only
        pub fn tids(&self) -> Vec<Tid> {
            self.slots
                .keys()
                .copied()
                .chain(
                    self.holds
                        .lock()
                        .unwrap()
                        .places
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| p.node.is_some())
                        .map(|(i, p)| host_hold_id(i, p.gen)),
                )
                .collect()
        }

        pub fn len(&self) -> usize {
            self.slots.len()
        }

        pub fn is_empty(&self) -> bool {
            self.slots.is_empty()
        }

        /// DN1 to DN3 from scratch ([`super::audit`]) over every thread and every live hold node.
        pub fn audit(&self) -> Result<(), alloc::string::String> {
            super::audit(self, &self.tids())
        }
    }

    impl Graph for HostGraph {
        type M = HostMutex;
        #[allow(clippy::unwrap_used)] // INVARIANT: host tests only
        fn slot(&self, tid: Tid) -> Option<&Slot<HostMutex>> {
            if super::is_hold(tid) {
                // (one place by the index, its generation checked: the work of a lookup does not depend on how many nodes there are)
                self.lookups
                    .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                self.probes
                    .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                let raw = tid & !super::HOLD_TAG;
                let (index, gen) = (raw as u32 as usize, (raw >> 32) as u32);
                let h = self.holds.lock().unwrap();
                return h
                    .places
                    .get(index)
                    .filter(|p| p.gen == gen)
                    .and_then(|p| p.node);
            }
            self.slots.get(&tid).map(|b| &**b)
        }
    }
}

/// DN1 to DN3 from scratch, at a quiescent point, for the threads `tids` (every thread of the graph): the edges, the lists of donors and the summaries agree,
/// the graph is acyclic, no chain is too long, and every effective priority and height is what the donors say.
#[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
pub fn audit<G: Graph>(g: &G, tids: &[Tid]) -> Result<(), String> {
    struct Snap {
        base: Prio,
        eff: Prio,
        h: u8,
        out: Option<Out>,
        gone: bool,
        first_in: Tid,
        n_in: u32,
        donors: [u32; PRIOS],
        hdonors: [u32; HEIGHTS],
        mask: u64,
        hmask: u8,
        mirror: (Prio, u8),
    }
    let mut snaps: Vec<(Tid, Snap)> = Vec::new();
    for &t in tids {
        let s = g
            .slot(t)
            .ok_or_else(|| alloc::format!("thread {t} has no node"))?;
        let n = s.node.lock();
        snaps.push((
            t,
            Snap {
                base: n.base,
                eff: n.eff,
                h: n.h,
                out: n.out,
                gone: n.gone,
                first_in: n.first_in,
                n_in: n.n_in,
                donors: n.donors,
                hdonors: n.hdonors,
                mask: n.mask,
                hmask: n.hmask,
                mirror: (s.side.eff(), s.side.h.load(Ordering::Acquire)),
            },
        ));
    }
    let find = |t: Tid| snaps.iter().find(|(x, _)| *x == t).map(|(_, s)| s);
    for (t, n) in &snaps {
        if n.mirror != (n.eff, n.h) {
            return Err(alloc::format!(
                "thread {t}: the mirrors {:?} are not eff {} h {}",
                n.mirror,
                n.eff,
                n.h
            ));
        }
        // the donors, from the edges
        let mut want_donors = [0u32; PRIOS];
        let mut want_h = [0u32; HEIGHTS];
        let mut edges = 0u32;
        let mut want_eff = n.base;
        let mut want_height = 0u8;
        for (d, dn) in &snaps {
            if dn.out.is_none_or(|o| o.to != *t) {
                continue;
            }
            let ds = g
                .slot(*d)
                .ok_or_else(|| alloc::format!("donor {d} has no node"))?;
            let (p, h) = ds.side.contribution();
            if (p, h) != (dn.eff, dn.h) {
                return Err(alloc::format!(
                    "edge {d} -> {t}: the donor contributed ({p}, {h}) and is at ({}, {})",
                    dn.eff,
                    dn.h
                ));
            }
            want_donors[p as usize] += 1;
            want_h[(h as usize).min(HEIGHTS - 1)] += 1;
            edges += 1;
            want_eff = want_eff.max(dn.eff);
            want_height = want_height.max(dn.h + 1);
        }
        if want_donors != n.donors || want_h != n.hdonors || edges != n.n_in {
            return Err(alloc::format!(
                "thread {t}: the summary of its donors is not the edges' ({edges} edges, {} counted)",
                n.n_in
            ));
        }
        let m = want_donors
            .iter()
            .enumerate()
            .fold(0u64, |m, (i, &c)| if c > 0 { m | (1 << i) } else { m });
        let hm = want_h
            .iter()
            .enumerate()
            .fold(0u8, |m, (i, &c)| if c > 0 { m | (1 << i) } else { m });
        if m != n.mask || hm != n.hmask {
            return Err(alloc::format!(
                "thread {t}: its masks do not say its counts"
            ));
        }
        if n.eff != want_eff {
            return Err(alloc::format!(
                "thread {t}: eff {} but the donors say {want_eff} (DN1)",
                n.eff
            ));
        }
        if n.h != want_height {
            return Err(alloc::format!(
                "thread {t}: height {} but the donors say {want_height}",
                n.h
            ));
        }
        // the list of donors: every edge in it once, doubly linked
        let mut seen = 0u32;
        let mut prev = 0;
        let mut cur = n.first_in;
        while cur != 0 {
            seen += 1;
            if seen > n.n_in {
                return Err(alloc::format!(
                    "thread {t}: its list of donors is longer than its edges (a cycle?)"
                ));
            }
            let c = g
                .slot(cur)
                .ok_or_else(|| alloc::format!("listed donor {cur} has no node"))?;
            if find(cur).and_then(|s| s.out).map(|o| o.to) != Some(*t)
                || c.side.prev_in.load(Ordering::Relaxed) != prev
            {
                return Err(alloc::format!("in-edge {cur} -> {t} has no mirror"));
            }
            prev = cur;
            cur = c.side.next_in.load(Ordering::Relaxed);
        }
        if seen != n.n_in {
            return Err(alloc::format!(
                "thread {t}: {seen} donors listed, {} edges",
                n.n_in
            ));
        }
        if n.gone && (n.out.is_some() || n.n_in != 0) {
            return Err(alloc::format!("thread {t} has gone with edges (DN3)"));
        }
        // (STR14) a thread lends to a hold's node only with a `Hold` edge, and a hold's node only to a thread with a `HoldOwner` edge, and has no base priority
        if let Some(o) = n.out {
            let ok = match (is_hold(*t), is_hold(o.to)) {
                (false, true) => o.kind == Kind::Hold,
                (true, false) => o.kind == Kind::HoldOwner,
                (true, true) => false,
                (false, false) => o.kind != Kind::Hold && o.kind != Kind::HoldOwner,
            };
            if !ok {
                return Err(alloc::format!(
                    "{t} -> {} is an edge of kind {:?} between these kinds of node",
                    o.to,
                    o.kind
                ));
            }
        }
        if is_hold(*t) && n.base != 0 {
            return Err(alloc::format!("hold node {t:x} has a base priority"));
        }
        // acyclic, bounded: the chain above, and the longest chain through this thread
        let mut hops = 0usize;
        let mut cur = *t;
        while let Some(o) = find(cur).and_then(|s| s.out) {
            hops += 1;
            if o.to == *t || hops > MAX_DONATION_DEPTH {
                return Err(alloc::format!(
                    "thread {t}: a cycle or a chain longer than the bound (DN2)"
                ));
            }
            cur = o.to;
        }
        if n.h as usize + hops > MAX_DONATION_DEPTH {
            return Err(alloc::format!(
                "thread {t}: a chain through it of {} edges (DN2)",
                n.h as usize + hops
            ));
        }
    }
    Ok(())
}
