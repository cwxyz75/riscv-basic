//! The priority donation graph (SCHED-SMP-SPEC 4.8, task 7): pure, no locks. It allocates only when a thread is added (`reserve_thread`, then
//! `add_thread`: the spawner's reportable step, T248); donating, revoking, retargeting and removing allocate nothing (the in-edges are an intrusive list).
//!
//! A thread has a *base* priority (its own attribute) and an *effective* priority: the maximum of its base and the
//! effective priority of every thread **donating** to it. A thread that blocks waiting for another (a `channel_call`
//! waiting for its server, a lock waiter waiting for the owner) lends its effective priority to that thread until the
//! wait ends. A thread has at most one out-edge (it blocks on one thing) and any number of in-edges.
//!
//! Every mutation returns the **change list**: the threads whose effective priority changed, in the order the change
//! propagates, at most `2 * (MAX_DONATION_DEPTH + 1)` of them (a retarget touches two chains). The kernel applies them to the run queues. To keep the
//! effective priority exact with bounded work, a donation that would close a cycle or make a chain longer than
//! `MAX_DONATION_DEPTH` is **refused** (no edge is made), so a propagation is never cut short:
//!
//! * **DN1** `eff(t) = max(base(t), eff(d) for every donor d of t)`, exactly (`audit` checks it from scratch);
//! * **DN2** the graph is acyclic;
//! * **DN3** an edge exists only while its donor is in the wait that made it (the kernel's side: every wait exit
//!   revokes; `remove_thread` drops a dying thread's edges).
//!
//! A thread blocked on a PI futex donates by an edge that carries the futex's key (`donate_pi`): the owner's death finds the futexes it owned
//! from its own donors (`pi_donor`), not by looking in every futex bucket (KSC3, T218 (2)).
#![allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing
)] // INVARIANT: every lookup is of a thread that `add_thread` put in `nodes` and `audit` checks that; the item arrays are sized for the longest chain

use crate::fmap::{FMap, NoMem};
use crate::futex::Key;
use crate::sched::{Prio, Tid};
use alloc::string::String;
use core::sync::atomic::{AtomicU64, Ordering};

/// The longest chain of donations: a donor, then up to this many hops to the thread that finally runs.
pub const MAX_DONATION_DEPTH: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub tid: Tid,
    pub eff: Prio,
}

/// A bounded change list: no allocation.
#[derive(Clone, Copy, Debug)]
pub struct Changes {
    items: [Change; 2 * (MAX_DONATION_DEPTH + 1)],
    len: usize,
}

impl Default for Changes {
    fn default() -> Changes {
        Changes::new()
    }
}

impl Changes {
    fn new() -> Changes {
        Changes {
            items: [Change { tid: 0, eff: 0 }; 2 * (MAX_DONATION_DEPTH + 1)],
            len: 0,
        }
    }
    fn push(&mut self, c: Change) {
        // (a chain has at most MAX_DONATION_DEPTH + 1 threads and a retarget touches two chains, so the list cannot
        // overflow)
        self.items[self.len] = c;
        self.len += 1;
    }
    pub fn as_slice(&self) -> &[Change] {
        &self.items[..self.len]
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DonateError {
    NoThread,
    /// The donation would close a cycle (a deadlock of blocked calls: their deadlines break it).
    Cycle,
    /// The chain would be longer than `MAX_DONATION_DEPTH`.
    TooDeep,
    /// `from` already lends to someone (`retarget` moves an edge).
    AlreadyDonating,
}

struct Node {
    base: Prio,
    eff: Prio,
    out: Option<Tid>,
    /// The PI futex the out-edge is for (the waiter of a PI futex lends to its owner), none for the edge of a call or a fence.
    pi_key: Option<Key>,
    /// The donors to this thread: the head of an intrusive list through the donors' own `next_in`/`prev_in` (a thread lends to at most one, so it
    /// is on at most one list).
    first_in: Option<Tid>,
    next_in: Option<Tid>,
    prev_in: Option<Tid>,
    /// The `channel_call` this thread is in (0: none; DC1): a server that reads one of its requests lends it the priority only while this is that
    /// request's call, checked in the take of the graph's lock that makes the edge, so a donation cannot outlive the call (`call_end` clears it and
    /// revokes in one take).
    call: u64,
}

#[derive(Default)]
pub struct Donations {
    nodes: FMap<Tid, Node>,
    /// The edges and donors visited by every operation so far: a count, not a clock, for the tests' work bounds (KSC3).
    work: AtomicU64,
}

impl Donations {
    pub const fn new() -> Donations {
        Donations {
            nodes: FMap::new(),
            work: AtomicU64::new(0),
        }
    }

    /// The edges and donors the operations have visited so far (the tests bound the work of one operation by the difference of two reads).
    pub fn work(&self) -> u64 {
        self.work.load(Ordering::Relaxed)
    }

    fn visit(&self) {
        self.work.fetch_add(1, Ordering::Relaxed);
    }

    /// Room for one more thread: the spawner's reportable step. The `add_thread` that follows, in the same critical section, allocates nothing.
    pub fn reserve_thread(&mut self) -> Result<(), NoMem> {
        self.nodes.reserve(1)
    }

    /// Add a thread at `base` (allocates only if `reserve_thread` was not called first).
    pub fn add_thread(&mut self, tid: Tid, base: Prio) -> Result<(), NoMem> {
        self.nodes
            .try_insert(
                tid,
                Node {
                    base,
                    eff: base,
                    out: None,
                    pi_key: None,
                    first_in: None,
                    next_in: None,
                    prev_in: None,
                    call: 0,
                },
            )
            .map(|_| ())
    }

    /// The donors to `tid`, in list order.
    fn ins(&self, tid: Tid) -> Ins<'_> {
        Ins {
            g: self,
            next: self.nodes.get(&tid).and_then(|n| n.first_in),
        }
    }

    /// Put `from` at the head of `to`'s list of donors.
    fn link(&mut self, from: Tid, to: Tid) {
        self.visit();
        let head = self.nodes[&to].first_in;
        if let Some(h) = head {
            self.nodes.get_mut(&h).expect("donor exists").prev_in = Some(from);
        }
        let f = self.nodes.get_mut(&from).expect("donor exists");
        f.out = Some(to);
        f.next_in = head;
        f.prev_in = None;
        self.nodes.get_mut(&to).expect("target exists").first_in = Some(from);
    }

    /// Take `from` off its target's list (its `out` is cleared); the target, if there was one.
    fn unlink(&mut self, from: Tid) -> Option<Tid> {
        self.visit();
        let n = self.nodes.get_mut(&from)?;
        let to = n.out.take()?;
        n.pi_key = None;
        let (next, prev) = (n.next_in.take(), n.prev_in.take());
        match prev {
            Some(p) => self.nodes.get_mut(&p).expect("donor exists").next_in = next,
            None => self.nodes.get_mut(&to).expect("target exists").first_in = next,
        }
        if let Some(nx) = next {
            self.nodes.get_mut(&nx).expect("donor exists").prev_in = prev;
        }
        Some(to)
    }

    /// The threads lending to `tid` (its donors), in list order (a walk over a walker's donors at the walk's end: T335 C, OD284).
    pub fn donors(&self, tid: Tid) -> impl Iterator<Item = Tid> + '_ {
        self.ins(tid)
    }

    pub fn eff(&self, tid: Tid) -> Option<Prio> {
        self.nodes.get(&tid).map(|n| n.eff)
    }

    pub fn base(&self, tid: Tid) -> Option<Prio> {
        self.nodes.get(&tid).map(|n| n.base)
    }

    /// The thread `from` lends to, if any.
    pub fn target(&self, from: Tid) -> Option<Tid> {
        self.nodes.get(&from)?.out
    }

    pub fn thread_count(&self) -> usize {
        self.nodes.len()
    }

    fn recompute(&self, tid: Tid) -> Prio {
        self.ins(tid)
            .map(|d| self.nodes[&d].eff)
            .fold(self.nodes[&tid].base, Prio::max)
    }

    /// Re-derive `tid`'s effective priority and carry any change up the out-chain, recording each change.
    fn propagate(&mut self, mut tid: Tid, out: &mut Changes) {
        loop {
            let new = self.recompute(tid);
            let node = self.nodes.get_mut(&tid).expect("thread exists");
            if node.eff == new {
                return;
            }
            node.eff = new;
            out.push(Change { tid, eff: new });
            match node.out {
                Some(next) => tid = next,
                None => return,
            }
        }
    }

    /// How many hops `from` is below the end of its chain (0 for a thread that lends to nobody).
    fn up(&self, mut tid: Tid) -> usize {
        let mut n = 0;
        while let Some(next) = self.nodes[&tid].out {
            self.visit();
            n += 1;
            tid = next;
        }
        n
    }

    /// The longest chain of donors below `tid` (0 for a thread nobody lends to).
    fn height(&self, tid: Tid) -> usize {
        self.ins(tid).map(|d| 1 + self.height(d)).max().unwrap_or(0)
    }

    pub fn set_base(&mut self, tid: Tid, base: Prio) -> Changes {
        let mut out = Changes::new();
        if let Some(n) = self.nodes.get_mut(&tid) {
            n.base = base;
            self.propagate(tid, &mut out);
        }
        out
    }

    /// `from` (which is about to block on `to`) lends its effective priority to `to` until `revoke(from)`.
    pub fn donate(&mut self, from: Tid, to: Tid) -> Result<Changes, DonateError> {
        let mut out = Changes::new();
        self.donate_into(from, to, &mut out)?;
        Ok(out)
    }

    /// `donate`, its changes added to `out` (a change list is a few hundred bytes: one per frame, KT13).
    pub fn donate_into(
        &mut self,
        from: Tid,
        to: Tid,
        out: &mut Changes,
    ) -> Result<(), DonateError> {
        if !self.nodes.contains_key(&from) || !self.nodes.contains_key(&to) {
            return Err(DonateError::NoThread);
        }
        if self.nodes[&from].out.is_some() {
            return Err(DonateError::AlreadyDonating);
        }
        // a cycle: `to`'s chain reaches `from` (or `from` is `to`)
        let mut t = to;
        loop {
            if t == from {
                return Err(DonateError::Cycle);
            }
            match self.nodes[&t].out {
                Some(next) => t = next,
                None => break,
            }
        }
        if self.height(from) + 1 + self.up(to) > MAX_DONATION_DEPTH {
            return Err(DonateError::TooDeep);
        }
        self.link(from, to);
        self.propagate(to, out);
        Ok(())
    }

    /// `donate_into` for a waiter of the PI futex `key`: the edge carries the key (`pi_donor`).
    pub fn donate_pi_into(
        &mut self,
        from: Tid,
        to: Tid,
        key: Key,
        out: &mut Changes,
    ) -> Result<(), DonateError> {
        self.donate_into(from, to, out)?;
        if let Some(n) = self.nodes.get_mut(&from) {
            n.pi_key = Some(key);
        }
        Ok(())
    }

    /// Does anybody lend to `tid`? (A thread that owns a PI futex with waiters has a donor: PF1.)
    pub fn has_donors(&self, tid: Tid) -> bool {
        self.nodes.get(&tid).is_some_and(|n| n.first_in.is_some())
    }

    /// A donor of `owner` that waits for a PI futex, and the futex's key: where the owner's death looks for the futexes it owned. The donors are
    /// walked from the most recent; the edges of calls and fences are passed over (so the look is as long as the run of such edges in front of the first PI waiter, bounded by
    /// the owner's donors, not constant: PF1 counts the walk in `work`, and the owner's death asks once per futex it owned).
    pub fn pi_donor(&self, owner: Tid) -> Option<(Tid, Key)> {
        self.ins(owner)
            .find_map(|d| self.nodes.get(&d).and_then(|n| n.pi_key).map(|k| (d, k)))
    }

    /// The PI futex `from` waits for, if it is a PI waiter with an edge.
    pub fn pi_key(&self, from: Tid) -> Option<Key> {
        self.nodes.get(&from).and_then(|n| n.pi_key)
    }

    /// The PI futex's unlock hands the lock over (T218 (1), KSC3): every thread of `waiters` (each lending to `old`, the owner that is unlocking)
    /// lends to `new` instead, in one step. Each move is two list operations; the priorities are derived once from `old` and once from `new`, so the
    /// work is linear in the waiters (one `retarget` each is quadratic: it derives the maximum over the growing donors of `new` every time). It cannot be
    /// refused: `new` has just ended its own donation (it lends to nobody, so nothing closes a cycle) and each waiter's chain already fitted under `old`,
    /// which is no shorter than `new`'s (none). A waiter that does not lend to `old` is left as it is. The changes go to `sink`, `old`'s chain first.
    pub fn hand_over(
        &mut self,
        old: Tid,
        new: Tid,
        waiters: impl Iterator<Item = Tid>,
        sink: &mut dyn FnMut(&[Change]),
    ) {
        if !self.nodes.contains_key(&new) || self.nodes[&new].out.is_some() {
            return; // (the caller revoked `new` first; nothing to move to otherwise)
        }
        for t in waiters {
            let Some(n) = self.nodes.get(&t) else {
                continue;
            };
            if n.out != Some(old) || t == new {
                continue;
            }
            let tag = n.pi_key;
            self.unlink(t);
            self.link(t, new);
            if let Some(n) = self.nodes.get_mut(&t) {
                n.pi_key = tag;
            }
        }
        self.propagate_to(old, sink);
        self.propagate_to(new, sink);
    }

    /// Derive the priorities from `t` up its chain and hand the changes to `sink` (a frame of its own: a change list is a few hundred bytes, KT13).
    #[inline(never)]
    fn propagate_to(&mut self, t: Tid, sink: &mut dyn FnMut(&[Change])) {
        let mut ch = Changes::new();
        self.propagate(t, &mut ch);
        sink(ch.as_slice());
    }

    /// `tid` is in call `call` (DC1; 0 ends it with no revoke: see [`Donations::call_end`]). A thread not in the graph is not recorded.
    pub fn call_begin(&mut self, tid: Tid, call: u64) {
        if let Some(n) = self.nodes.get_mut(&tid) {
            n.call = call;
        }
    }

    /// `tid`'s call ended (DC1): it is in none, and whatever it lent goes back, in one change.
    pub fn call_end(&mut self, tid: Tid) -> Changes {
        if let Some(n) = self.nodes.get_mut(&tid) {
            n.call = 0;
        }
        self.revoke(tid)
    }

    /// `from` lends to `to` (`donate`) only if it is still in call `call` (DC1: the reader of a request lends from its caller while that call lasts).
    /// Nothing changes for a call that has ended (or a thread that is gone).
    pub fn donate_for_call(
        &mut self,
        from: Tid,
        call: u64,
        to: Tid,
    ) -> Result<Changes, DonateError> {
        if call == 0 || self.nodes.get(&from).map(|n| n.call) != Some(call) {
            return Ok(Changes::new());
        }
        self.donate(from, to)
    }

    /// End `from`'s donation (its wait ended): whatever it lifted drops back.
    pub fn revoke(&mut self, from: Tid) -> Changes {
        let mut out = Changes::new();
        self.revoke_into(from, &mut out);
        out
    }

    /// `revoke`, its changes added to `out`.
    pub fn revoke_into(&mut self, from: Tid, out: &mut Changes) {
        if let Some(to) = self.unlink(from) {
            self.propagate(to, out);
        }
    }

    /// Move `from`'s edge to `to` (revoke, then donate), as one change list. On a refusal the old edge is restored
    /// (nothing changes).
    pub fn retarget(&mut self, from: Tid, to: Tid) -> Result<Changes, DonateError> {
        let mut all = Changes::new();
        self.retarget_into(from, to, &mut all)?;
        Ok(all)
    }

    /// `retarget`, its net changes added to `all` (each step a frame of its own: a change list and the priorities before are a few hundred
    /// bytes each, KT13).
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: nb counts distinct threads of two chains of at most MAX_DONATION_DEPTH + 1, the array's length; nodes on a chain exist (DN1)
    pub fn retarget_into(
        &mut self,
        from: Tid,
        to: Tid,
        all: &mut Changes,
    ) -> Result<(), DonateError> {
        let old = self.nodes.get(&from).ok_or(DonateError::NoThread)?.out;
        if !self.nodes.contains_key(&to) {
            return Err(DonateError::NoThread);
        }
        // the effective priorities of everything either chain can touch, before anything moves
        // (two chains of at most MAX_DONATION_DEPTH + 1 threads each: an array, nothing allocated)
        let mut before = [(0 as Tid, 0 as Prio); 2 * (MAX_DONATION_DEPTH + 1)];
        let mut nb = 0;
        if let Some(o) = old {
            nb = self.chain_prios(o, &mut before, nb);
        }
        nb = self.chain_prios(to, &mut before, nb);
        self.retarget_move(from, to, old, &before[..nb], all)
    }

    /// Add the threads of `start`'s chain that are not in `before[..nb]` yet, with their effective priorities; the new count.
    #[allow(clippy::arithmetic_side_effects, clippy::indexing_slicing)] // INVARIANT: as `retarget_into`
    fn chain_prios(&self, start: Tid, before: &mut [(Tid, Prio)], mut nb: usize) -> usize {
        let mut t = Some(start);
        while let Some(x) = t {
            if !before[..nb].iter().any(|&(y, _)| y == x) {
                before[nb] = (x, self.nodes[&x].eff);
                nb += 1;
            }
            t = self.nodes[&x].out;
        }
        nb
    }

    /// The move of `retarget_into`: revoke, donate, and the net list (a thread lowered by the revoke and raised back by the donation did not
    /// change), in the order the changes propagated; on a refusal the old edge is restored.
    #[inline(never)]
    fn retarget_move(
        &mut self,
        from: Tid,
        to: Tid,
        old: Option<Tid>,
        before: &[(Tid, Prio)],
        all: &mut Changes,
    ) -> Result<(), DonateError> {
        let tag = self.nodes.get(&from).and_then(|n| n.pi_key);
        let mut first = Changes::new();
        self.revoke_into(from, &mut first);
        self.retarget_donate((from, to, old, tag), (first.as_slice(), before), all)
    }

    /// The second half of `retarget_move` (a frame of its own: the change lists are a few hundred bytes each, KT13): the donation and the net list.
    #[allow(clippy::indexing_slicing)] // INVARIANT: a changed thread is a node (DN1)
    #[inline(never)]
    fn retarget_donate(
        &mut self,
        (from, to, old, tag): (Tid, Tid, Option<Tid>, Option<Key>),
        (first, before): (&[Change], &[(Tid, Prio)]),
        all: &mut Changes,
    ) -> Result<(), DonateError> {
        let mut second = Changes::new();
        if let Err(e) = self.donate_into(from, to, &mut second) {
            if let Some(o) = old {
                let _ = self.donate_into(from, o, &mut second); // (restores the edge; cannot fail: it existed a moment ago; its changes undo the revoke's and are dropped)
                if let Some(n) = self.nodes.get_mut(&from) {
                    n.pi_key = tag;
                }
            }
            return Err(e);
        }
        if let Some(n) = self.nodes.get_mut(&from) {
            n.pi_key = tag;
        }
        self.net_changes(first, before, all);
        self.net_changes(second.as_slice(), before, all);
        Ok(())
    }

    /// Add to `all` the threads of `changes` whose effective priority is not what it was `before` and that it does not list yet.
    #[allow(clippy::indexing_slicing)] // INVARIANT: a changed thread is a node (DN1)
    fn net_changes(&self, changes: &[Change], before: &[(Tid, Prio)], all: &mut Changes) {
        for c in changes {
            let net = self.nodes[&c.tid].eff;
            let was = before.iter().find(|&&(t, _)| t == c.tid).map(|&(_, e)| e);
            let listed = all.as_slice().iter().any(|x| x.tid == c.tid);
            if !listed && was != Some(net) {
                all.push(Change {
                    tid: c.tid,
                    eff: net,
                });
            }
        }
    }

    /// Forget a thread: its out-edge and every in-edge go with it.
    pub fn remove_thread(&mut self, tid: Tid) -> Changes {
        let mut out = Changes::new();
        if !self.nodes.contains_key(&tid) {
            return out;
        }
        // (the donors are taken off one at a time: no list of them is made)
        while let Some(d) = self.nodes[&tid].first_in {
            self.unlink(d);
        }
        let target = self.unlink(tid);
        self.nodes.remove(&tid);
        if let Some(to) = target {
            self.propagate(to, &mut out);
        }
        out
    }

    /// DN1 to DN3 from scratch: the edges are consistent, the graph is acyclic and no chain is too long, and every
    /// effective priority equals the recomputed maximum.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
    pub fn audit(&self) -> Result<(), String> {
        for (&t, n) in self.nodes.iter() {
            if let Some(o) = n.out {
                if !self.nodes.contains_key(&o) || !self.ins(o).any(|d| d == t) {
                    return Err(alloc::format!("edge {t} -> {o} has no mirror"));
                }
            }
            if n.pi_key.is_some() && n.out.is_none() {
                return Err(alloc::format!("thread {t} has a PI futex key and no edge"));
            }
            let mut prev = None;
            let mut seen = 0usize;
            for d in self.ins(t) {
                seen += 1;
                let dn = self.nodes.get(&d);
                if dn.and_then(|x| x.out) != Some(t) || dn.and_then(|x| x.prev_in) != prev {
                    return Err(alloc::format!("in-edge {d} -> {t} has no mirror"));
                }
                if seen > self.nodes.len() {
                    return Err(alloc::format!("thread {t}: its donor list has a cycle"));
                }
                prev = Some(d);
            }
            // acyclic, bounded
            let mut hops = 0;
            let mut cur = t;
            while let Some(next) = self.nodes[&cur].out {
                hops += 1;
                if next == t || hops > MAX_DONATION_DEPTH {
                    return Err(alloc::format!(
                        "thread {t}: cycle or chain longer than the bound"
                    ));
                }
                cur = next;
            }
            let want = self.recompute(t);
            if n.eff != want {
                return Err(alloc::format!(
                    "thread {t}: eff {} but the donors say {want} (DN1)",
                    n.eff
                ));
            }
        }
        // every out-edge is on exactly one list (counted from the lists)
        let edges = self.nodes.iter().filter(|(_, n)| n.out.is_some()).count();
        let listed: usize = self.nodes.iter().map(|(&t, _)| self.ins(t).count()).sum();
        if edges != listed {
            return Err(alloc::format!("{edges} edges, {listed} on the donor lists"));
        }
        Ok(())
    }
}

/// The donors of a thread, by the intrusive list.
struct Ins<'a> {
    g: &'a Donations,
    next: Option<Tid>,
}

impl Iterator for Ins<'_> {
    type Item = Tid;
    fn next(&mut self) -> Option<Tid> {
        let cur = self.next?;
        self.g.visit();
        self.next = self.g.nodes.get(&cur).and_then(|n| n.next_in);
        Some(cur)
    }
}
