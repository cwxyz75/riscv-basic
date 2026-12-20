//! The priority-inheritance futex (L23, SCHED-SMP-SPEC 4.8, "PI futex"): the lock word's protocol and the queue of waiters, as pure logic over a
//! `Word` (the 64-bit word in user memory) and the donation graph (`kcore::donate`: a node and a lock per thread, TTB2).
//!
//! The word: 64 bits, 8-byte aligned (OD289); 0 is free; otherwise bits 0 to 61 hold the owner's thread id, bit 62 `OWNER_DIED`, bit 63 `WAITERS`.
//! User code locks by a compare-and-swap of 0 to its own id and unlocks by a compare-and-swap of its id to 0; either failing enters the kernel,
//! which does the rest here under the key's bucket lock. Every thread id fits (the counter refuses at `sched::MAX_TID`, 2^62 - 1: CNT1).
//!
//! A waiter is queued in effective-priority order (FIFO among equals) and **donates** to the owner; the unlock hands the lock to the head, revokes
//! its donation and retargets the others to it, so the highest-priority waiter always gets the lock (PF2).
//!
//! **No allocation (NR10).** A waiter's place is its thread's own [`FutexNode`] (`kcore::futex`), linked into its key's ring in a **two-level priority list**
//! (Linux's `plist`): the ring is in priority order, best first and first come first among equals, and one node of each priority (the first of its
//! level) is linked into a list of levels. The **head** of the ring (the best waiter, and so the unlock's pick, in O(1)) carries the lock's record, its
//! owner, and hands it to the next waiter when it leaves, in O(1). Filing a waiter costs the number of distinct priorities among the lock's waiters (at
//! most `PRIO_MAX + 1`); leaving costs nothing in the number of waiters. A waiter whose effective priority moves while it waits is marked
//! ([`FutexNode::mark_stale`], from the donation graph's change) and files itself again when its thread runs ([`PiFutexes::refile`]): no lock but its
//! own bucket's is taken for it, so no change of priority takes a second bucket lock. Nothing here can be refused for want of memory. While a thread is queued the word names
//! a live thread and the graph holds the waiter's edge to it (PF1). A waiter that times out, is killed or interrupted leaves the queue
//! (`cancel`) and is revoked; the last one to leave a futex clears the word's `WAITERS` bit (one compare-and-swap, under the bucket lock that every
//! enqueue also takes, so a waiter that arrives later sets it again: PF1), so the owner's next user-mode unlock succeeds with no call.
//!
//! The kernel owner's death poisons the word (`OWNER_DIED`, owner kept) and wakes every waiter, which reports BAD_STATE (`owner_died_one`, a futex
//! at a time: the owner's donors name the futexes, `donate::first_donor`, so nothing looks in the buckets). The kernel never guesses a recovery.
//!
//! The compare-and-swap loops of `lock` and `unlock` try at most [`SETTLE_TRIES`] times against a word that other harts keep changing, and then
//! answer [`PiError::Unsettled`] before they have changed anything: that is no answer of a system call (NR7): the kernel lets every lock go, passes a
//! preemption point and makes the step again, and each round follows sixteen swaps lost to other threads' stores. `poison` gives up after as many.

use crate::donate::{self, Change, Graph, Kind};
use crate::futex::{FutexNode, KeyList, NodeId, Nodes};
use crate::sched::Tid;

/// Where the priority changes of an operation go as it makes them (the kernel applies each to the run queues once the changed thread's lock is let go): nothing
/// is collected.
pub type Sink<'a> = &'a mut dyn FnMut(Change);

/// What an operation tells as it goes: the priority changes (the sink), and the waiters it ended, to be woken (called with the bucket's lock held, one wake or a few
/// at a time, as a plain futex's are).
pub type Outs<'a, 'b> = (Sink<'a>, &'b mut dyn FnMut(&[Tid]));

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
    /// The word changed under the call `SETTLE_TRIES` times in a row (another hart kept storing to it). Nothing was queued or handed over, so there is
    /// nothing to undo: the caller lets its locks go, passes a preemption point and makes the step again (NR7). Never the answer of a system call.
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
}

/// What the caller of `lock` knows of the thread a lock word names (`live`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// A live thread that may own the lock: it is waited for (and lent a priority).
    Live,
    /// Not a live thread that may own it: the lock is poisoned (`OWNER_DIED`) and the call answers BAD_STATE.
    Gone,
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

/// The PI futexes of one bucket (the kernel keeps one per futex bucket, under the bucket's lock): a list of the heads of the keys that have waiters. A key's
/// head is its best waiter's node and carries the record (the owner); the other waiters are in its ring, in priority order (the module's doc).
#[derive(Debug, Default)]
pub struct PiFutexes {
    list: KeyList,
    bucket: u32,
}

impl PiFutexes {
    pub const fn new(bucket: u32) -> PiFutexes {
        PiFutexes {
            list: KeyList::new(),
            bucket,
        }
    }

    /// The longest walk of the heads since the last call.
    pub fn take_walk(&mut self) -> u32 {
        self.list.take_walk()
    }

    /// The head of `key`'s waiters, or 0.
    fn head_of<N: Nodes>(&mut self, n: &N, key: Key) -> NodeId {
        self.list.find(n, &key.words())
    }

    /// File `x` (not linked, its priority set) into the ring headed by `h` (the key's head, there is one) in priority order, first come first among equals.
    /// The cost is the walk of the levels, at most one for each priority.
    fn file<N: Nodes>(&mut self, n: &N, h: NodeId, x: NodeId) {
        let (hn, xn) = (n.node(h), n.node(x));
        let p = xn.filed_prio();
        // (the negative control `fault-pi-no-levels`: a waiter goes to the end of the ring whatever its priority)
        if cfg!(feature = "fault-pi-no-levels") {
            crate::futex::ring_before(n, h, x);
            xn.set_head(false);
            xn.set_lvl(false);
            return;
        }
        if p > hn.filed_prio() {
            // (a new top level: `x` becomes the head, and takes the place of `h` in the bucket's list)
            crate::futex::ring_before(n, h, x);
            xn.set_owner(hn.owner());
            xn.set_head(true);
            hn.set_head(false);
            self.list.replace_head(n, h, x);
            xn.set_lvl(true);
            xn.set_lvl_prev(0);
            xn.set_lvl_next(h);
            hn.set_lvl_prev(x);
            return;
        }
        let mut level = h;
        loop {
            let l = n.node(level);
            let next = l.lvl_next();
            // (the end of this level: before the next level's first node, or at the end of the ring, which is just before the head)
            let before = if next == 0 { h } else { next };
            if l.filed_prio() == p {
                crate::futex::ring_before(n, before, x);
                xn.set_head(false);
                xn.set_lvl(false);
                return;
            }
            if next == 0 || n.node(next).filed_prio() < p {
                crate::futex::ring_before(n, before, x);
                xn.set_head(false);
                xn.set_lvl(true);
                xn.set_lvl_prev(level);
                xn.set_lvl_next(next);
                l.set_lvl_next(x);
                if next != 0 {
                    n.node(next).set_lvl_prev(x);
                }
                return;
            }
            level = next;
        }
    }

    /// Take `id` out of its key's ring and out of its level (the next waiter of its level, if there is one, becomes the level's first). When it was the head
    /// and others wait, the next one in the ring is the new head and carries the owner. Returns the new head or 0.
    fn unlink<N: Nodes>(&mut self, n: &N, id: NodeId) -> NodeId {
        let node = n.node(id);
        if node.is_lvl() {
            let succ_id = node.key_next();
            let succ = n.node(succ_id);
            let (lp, ln) = (node.lvl_prev(), node.lvl_next());
            if succ_id != id && !succ.is_lvl() {
                // (the level goes on with its next waiter)
                succ.set_lvl(true);
                succ.set_lvl_prev(lp);
                succ.set_lvl_next(ln);
                if lp != 0 {
                    n.node(lp).set_lvl_next(succ_id);
                }
                if ln != 0 {
                    n.node(ln).set_lvl_prev(succ_id);
                }
            } else {
                // (the level goes: the levels round it are joined)
                if lp != 0 {
                    n.node(lp).set_lvl_next(ln);
                }
                if ln != 0 {
                    n.node(ln).set_lvl_prev(lp);
                }
            }
        }
        self.list.remove(n, id)
    }

    /// The waiters of the key headed by `h` all end with `outcome`: unlinked, their donations revoked, woken (`then`, one at a time, under the lock as a plain
    /// wake's are). The record goes with its last waiter. Nothing is allocated.
    fn end_all<N: Nodes, G: Graph>(
        &mut self,
        (n, d): (&N, &G),
        h: NodeId,
        end: u8,
        (sink, then): Outs<'_, '_>,
    ) {
        let last = n.node(h).key_prev();
        let mut cur = h;
        loop {
            let c = n.node(cur);
            let (next, at_end, tid) = (c.key_next(), cur == last, c.tid());
            self.unlink(n, cur);
            donate::revoke(d, tid, sink);
            // (the node's last touch, before the wake: the woken thread finds its outcome)
            c.end_with(end);
            then(&[tid]);
            if at_end {
                break;
            }
            cur = next;
        }
    }

    /// The record of `key` (headed by `h`) no longer matches the word (user code stored to it outside the protocol: a plain store, a fast-path lock after an
    /// unlock that was not ours): its waiters are ended with `Died`, their donations revoked, and the record dissolved.
    fn dissolve<N: Nodes, G: Graph>(&mut self, nd: (&N, &G), h: NodeId, out: Outs<'_, '_>) {
        self.end_all(nd, h, crate::futex::DIED, out);
    }

    /// `futex_lock_pi` for thread `me` (its node, armed) on `key`. `live(t)` says whether `t` is a live thread of the caller's process. Needs `me` registered
    /// in `d`. With `wait` false a lock that is held is not waited for (`WouldBlock`, nothing queued). On `Blocked` the caller sleeps and then asks
    /// `still_waiting`/`cancel`; the priority changes of a `Blocked` and of a stale record's dissolution go to `sink`, and the waiters that dissolution ended are
    /// woken through `then`. Allocates nothing, so nothing is refused for want of memory.
    #[allow(clippy::too_many_arguments)] // the nodes and the graph, the word, the key, the caller, its process's threads, whether to wait, and where the changes and the wakes go
    pub fn lock<W: Word, L, G: Graph, N: Nodes>(
        &mut self,
        nd: (&N, &G),
        w: &W,
        key: impl Into<Key>,
        me: &FutexNode,
        live: impl Fn(Tid) -> L,
        wait: bool,
        out: Outs<'_, '_>,
    ) -> Result<Lock, PiError>
    where
        L: Into<Owner>,
    {
        let key = key.into();
        let tid = me.tid();
        debug_assert!(tid != 0 && tid <= MAX_TID, "a thread id fits the lock word");
        let mut tries = 0usize;
        loop {
            // (the bound is checked here, before anything is changed: a pass that went round has queued and handed over nothing)
            if tries >= SETTLE_TRIES {
                return Err(PiError::Unsettled);
            }
            tries = tries.saturating_add(1);
            let v = w.load();
            if v == 0 {
                if w.cas(0, tid).is_ok() {
                    return Ok(Lock::Acquired);
                }
                continue;
            }
            if v & OWNER_DIED != 0 {
                return Err(PiError::BadState);
            }
            let owner = v & OWNER_MASK;
            if owner == tid {
                return Err(PiError::BadState); // a relock would wait for itself
            }
            match live(owner).into() {
                Owner::Live => {}
                Owner::Gone => {
                    // the owner is gone and no one handed the lock over: poison it, as an owner that died with waiters would have
                    let _ = w.cas(v, (v | OWNER_DIED) & !WAITERS);
                    return Err(PiError::BadState);
                }
            }
            if !wait {
                return Ok(Lock::WouldBlock);
            }
            if v & WAITERS == 0 && w.cas(v, v | WAITERS).is_err() {
                continue; // the word changed: look again
            }
            // (the word names another owner than the record does: user code stored to it outside the protocol; the old waiters are ended)
            let r = self.block_on(nd, key, me, owner, out);
            if r.is_err() {
                self.refused(
                    nd.0,
                    w,
                    key,
                    owner,
                    matches!(live(owner).into(), Owner::Gone),
                );
            }
            return r;
        }
    }

    /// A refused edge, after `WAITERS` was set: nobody is queued for it. An owner that is `gone` by now ended between the look and the edge (on
    /// another hart, with no lock between them): the word is poisoned, as the look would have done. A frame of its own (KT13).
    #[inline(never)]
    fn refused<W: Word, N: Nodes>(&mut self, n: &N, w: &W, key: Key, owner: Tid, gone: bool) {
        self.clear_waiters(n, w, key);
        if gone {
            let v = w.load();
            if v & OWNER_MASK == owner && v & OWNER_DIED == 0 {
                let _ = w.cas(v, (v | OWNER_DIED) & !WAITERS);
            }
        }
    }

    /// The word of `key` loses its `WAITERS` bit when no waiter is queued for it (one compare-and-swap: a failure means somebody else moved the word, and
    /// a poisoned word keeps the state it has). The caller holds the key's bucket lock, which every enqueue takes too.
    fn clear_waiters<W: Word, N: Nodes>(&mut self, n: &N, w: &W, key: Key) {
        if self.head_of(n, key) != 0 {
            return;
        }
        let v = w.load();
        if v & WAITERS != 0 && v & OWNER_DIED == 0 {
            let _ = w.cas(v, v & !WAITERS);
        }
    }

    /// `lock`'s wait: `me` joins the queue of `key` (owned by `owner`) and lends its priority to the owner (a frame of its own: KT13).
    fn block_on<N: Nodes, G: Graph>(
        &mut self,
        nd: (&N, &G),
        key: Key,
        me: &FutexNode,
        owner: Tid,
        (sink, then): Outs<'_, '_>,
    ) -> Result<Lock, PiError> {
        let (n, d) = nd;
        self.enqueue_waiter(nd, key, me, owner, (&mut *sink, then));
        match donate::donate(d, (me.tid(), owner), Kind::Pi(key), sink) {
            Ok(()) => Ok(Lock::Blocked),
            // (a cycle or a chain too long, a thread the graph does not know or that is leaving, or one already lending: the waiter leaves the queue)
            Err(_) => {
                self.leave_queue(n, me);
                Err(PiError::BadState)
            }
        }
    }

    /// `block_on`'s queueing of `me` on `key`.
    fn enqueue_waiter<N: Nodes, G: Graph>(
        &mut self,
        (n, d): (&N, &G),
        key: Key,
        me: &FutexNode,
        owner: Tid,
        out: Outs<'_, '_>,
    ) {
        let mut h = self.head_of(n, key);
        if h != 0 && n.node(h).owner() != owner {
            self.dissolve((n, d), h, out);
            h = 0;
        }
        // (filed at the effective priority the graph has now; a change after this marks the node, and its thread files it again)
        let prio = donate::eff(d, me.tid()).unwrap_or(0);
        me.begin(&key.words(), 0, self.bucket, true);
        me.set_prio(prio);
        let id = me.id();
        if h == 0 {
            self.list.push_back(n, id, 0);
            me.set_lvl(true);
            me.set_lvl_prev(0);
            me.set_lvl_next(0);
            me.set_owner(owner);
        } else {
            self.file(n, h, id);
        }
        me.end_with(crate::futex::QUEUED);
        // (a change of priority between the read above and the store just made found the node not queued and marked nothing: look again now that it is, with the bucket
        // lock and the graph still ours; a change after this look finds it queued and marks it)
        self.refile((n, d), me);
    }

    /// `futex_unlock_pi` by `me`: the lock goes to the head of the queue, or the word becomes 0. Allocates nothing; the changes go to `sink`.
    pub fn unlock<W: Word, G: Graph, N: Nodes>(
        &mut self,
        nd: (&N, &G),
        w: &W,
        key: impl Into<Key>,
        me: Tid,
        out: Outs<'_, '_>,
    ) -> Result<Unlock, PiError> {
        let key = key.into();
        let (n, d) = nd;
        debug_assert!(me != 0 && me <= MAX_TID, "a thread id fits the lock word");
        let (sink, then) = out;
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
            // (NR10: the waiters whose priority moved and that have not yet filed themselves again are filed now, so the head is the best waiter of this moment and
            // the lock never goes to a lower one than another waiter's; bounded by the waiters, as the hand-off's retargeting is)
            let mut h = self.best_head((n, d), key);
            // (a record of another owner than the word's: user stores made it stale; its waiters are ended, and this unlock frees the word)
            if h != 0 && n.node(h).owner() != me {
                self.dissolve((n, d), h, (&mut *sink, &mut *then));
                h = 0;
            }
            if h == 0 {
                // nobody queued (a `WAITERS` bit left by a waiter that gave up): free
                if w.cas(v, 0).is_err() {
                    continue;
                }
                return Ok(Unlock::Free);
            }
            match self.grant((n, d), w, (v, h), me, (&mut *sink, &mut *then)) {
                Some(to) => return Ok(Unlock::Handed { to }),
                None => continue, // a waiter set `WAITERS` meanwhile: again
            }
        }
    }

    /// `unlock`'s last step: the word `v` goes to the head `h` of the queue (with `WAITERS` if others wait) and the hand-off is made. `None`: the word changed under the
    /// swap, so nothing was done (a frame of its own: KT13).
    #[inline(never)]
    fn grant<W: Word, G: Graph, N: Nodes>(
        &mut self,
        (n, d): (&N, &G),
        w: &W,
        (v, h): (u64, NodeId),
        me: Tid,
        out: Outs<'_, '_>,
    ) -> Option<Tid> {
        let first = n.node(h);
        let more = first.key_next() != h;
        let to = first.tid();
        let new = to | if more { WAITERS } else { 0 };
        w.cas(v, new).ok()?;
        self.hand_off((n, d), (me, h), more, out);
        Some(to)
    }

    /// The head of `key`'s ring once the waiters marked stale are filed again (a frame of its own: KT13).
    #[inline(never)]
    fn best_head<N: Nodes, G: Graph>(&mut self, (n, d): (&N, &G), key: Key) -> NodeId {
        self.refile_stale((n, d), key);
        self.head_of(n, key)
    }

    /// File again every waiter of `key` that is marked stale (a change of its priority reached it after it was filed and its thread has not run since). One walk of
    /// the ring as it is at the start (its length is counted first): linear in the waiters, and bounded whatever other harts mark meanwhile (a mark that lands after
    /// the walk is a change after the unlock's decision).
    #[inline(never)]
    fn refile_stale<N: Nodes, G: Graph>(&mut self, (n, d): (&N, &G), key: Key) {
        let h = self.head_of(n, key);
        if h == 0 {
            return;
        }
        let mut left = 1usize;
        let mut cur = n.node(h).key_next();
        while cur != h && cur != 0 {
            left = left.saturating_add(1);
            cur = n.node(cur).key_next();
        }
        cur = h;
        while left > 0 && cur != 0 {
            let c = n.node(cur);
            let next = c.key_next(); // (before the refile moves it)
            if c.is_stale() {
                self.refile((n, d), c);
            }
            cur = next;
            left = left.saturating_sub(1);
        }
    }

    /// `unlock`'s hand-off by `old` to `first` (the head of its key's ring; `more`: others still wait): it is granted, its donation goes, and every other
    /// waiter's donation moves to it, in one step (each waiter's edge ends and is made again: linear in the waiters, as it always was; a frame of its own:
    /// KT13). The hand-over itself, the pick of the best waiter and the head's leaving, are O(1) and cost nothing in the number of waiters.
    fn hand_off<N: Nodes, G: Graph>(
        &mut self,
        (n, d): (&N, &G),
        (old, first_id): (Tid, NodeId),
        more: bool,
        (sink, then): Outs<'_, '_>,
    ) {
        let first = n.node(first_id);
        let to = first.tid();
        let last = first.key_prev();
        let rest = self.unlink(n, first_id);
        if rest != 0 {
            n.node(rest).set_owner(to);
        }
        donate::revoke(d, to, sink);
        // (each waiter's lend moves from the old owner to the new one: its edge ends and is made again, the key with it; a waiter that does not lend to the old
        // owner is left as it is. The new owner lends to nobody, but the new edge can still be refused: between the end of the old edge and the making of the new
        // one a maker below the waiter may have made a chain that is now too long, or the waiter is leaving. Such a waiter has no donation to the owner, which PF1
        // does not allow of a queued waiter, so it leaves the queue and is woken with `Died` (BAD_STATE), as a waiter whose edge is refused at its lock is)
        if more {
            let mut cur = rest;
            loop {
                let c = n.node(cur);
                let (next, at_end, t) = (c.key_next(), cur == last, c.tid());
                let ended = donate::revoke_edge(
                    d,
                    t,
                    |o| o.to == old && matches!(o.kind, Kind::Pi(_)),
                    sink,
                );
                if let Some(out) = ended {
                    if donate::donate(d, (t, to), out.kind, sink).is_err() {
                        self.unlink(n, cur);
                        c.end_with(crate::futex::DIED);
                        then(&[t]);
                    }
                }
                if at_end {
                    break;
                }
                cur = next;
            }
        }
        // (the last touch: the thread may free its node once it sees it)
        first.end_with(crate::futex::GRANTED);
    }

    /// How the wait of `who` ended, if the owner ended it (and forget that): the node is the thread's own again.
    pub fn take_outcome(who: &FutexNode) -> Option<Outcome> {
        match who.state() {
            crate::futex::GRANTED => {
                who.end_with(crate::futex::FREE);
                Some(Outcome::Granted)
            }
            crate::futex::DIED => {
                who.end_with(crate::futex::FREE);
                Some(Outcome::Died)
            }
            _ => None,
        }
    }

    /// Is `who` still queued (not handed the lock, not woken by its owner's death)? No lock: its state, which an ender writes last.
    pub fn still_waiting(who: &FutexNode) -> bool {
        who.is_queued()
    }

    /// `who`, queued, gives up (a timeout, a kill, an interrupt): it leaves the queue and its donation is revoked (the priorities that moved go to
    /// `sink`); nothing if it was not queued (it was handed the lock or woken meanwhile). The last waiter to leave a futex clears the word's `WAITERS`
    /// bit with one compare-and-swap (T216 (1)): `word` is the word the caller found for the key, translated only (nothing committed), under the
    /// caller's address-space lock; `None` when it could not (the process is gone, the page is not there): the bit stays and the owner's next unlock
    /// falls to the kernel once, which finds no queue and writes 0.
    pub fn cancel<W: Word, G: Graph, N: Nodes>(
        &mut self,
        (n, d): (&N, &G),
        who: &FutexNode,
        word: Option<&W>,
        sink: Sink<'_>,
    ) {
        if !who.is_queued() {
            return;
        }
        let key = who.key();
        self.unlink(n, who.id());
        donate::revoke(d, who.tid(), sink);
        who.end_with(crate::futex::FREE);
        if let Some(w) = word {
            self.clear_waiters(n, w, key);
        }
    }

    /// The thread of `who` has its place in the queue filed again at its effective priority now: the thread was marked (`FutexNode::mark_stale`) when a
    /// change of priority reached it, and it calls this, under its bucket's lock, when it runs. The mark is taken **first**, so a change that comes while this
    /// reads the priority marks it again. A waiter alone in its key's queue has only to be told its new level.
    pub fn refile<G: Graph, N: Nodes>(&mut self, (n, d): (&N, &G), who: &FutexNode) {
        who.take_stale();
        if !who.is_queued() {
            return;
        }
        let e = donate::eff(d, who.tid()).unwrap_or(0);
        if e == who.filed_prio() {
            return;
        }
        let id = who.id();
        if who.key_next() == id {
            who.set_prio(e);
            return;
        }
        let owner = who.owner();
        let was_head = who.is_head();
        let new_head = self.unlink(n, id);
        // (the owner of a record went with its head: the new head has it already; a node that was not the head has none of its own to give)
        let _ = (owner, was_head);
        let h = if new_head != 0 {
            new_head
        } else {
            self.head_of(n, who.key())
        };
        who.set_prio(e);
        self.file(n, h, id);
    }

    /// The key `who` is queued on, if it is queued (the give-up path finds its word by it).
    pub fn queued_key(who: &FutexNode) -> Option<Key> {
        who.is_queued().then(|| who.key())
    }

    /// Thread `dead` has gone: the record of `key` (which it owns) ends. `donor` is the waiter of it that named the key (`donate::first_donor`). `word` is
    /// the word's value now (`None` if its page is gone). The waiters end with `Died`, their donations are revoked (to `sink`) and they are woken (`then`).
    /// Returns whether the word is to be poisoned (`OWNER_DIED`: the word still names the dead thread or is gone); a word that names
    /// someone else is left alone (the record is dissolved). A `donor` still lending to `dead` afterwards (it left the queue meanwhile, or the record
    /// was not the dead thread's: PF1 says neither happens with the donor's edge in place) is revoked, so the loop that asks for the next donor ends.
    /// Allocates nothing.
    pub fn owner_died_one<G: Graph, N: Nodes>(
        &mut self,
        nd: (&N, &G),
        (dead, donor): (Tid, Tid),
        key: impl Into<Key>,
        word: Option<u64>,
        out: Outs<'_, '_>,
    ) -> bool {
        let key = key.into();
        let (n, d) = nd;
        let (sink, then) = out;
        let poison = self.end_record_of(nd, dead, key, word, (&mut *sink, then));
        // (a donor whose edge does not name this key is left to its own record: it is not this futex's waiter)
        donate::revoke_edge(d, donor, |o| o.to == dead && o.kind == Kind::Pi(key), sink);
        let _ = n;
        poison
    }

    /// `owner_died_one`'s end of the record.
    fn end_record_of<N: Nodes, G: Graph>(
        &mut self,
        nd: (&N, &G),
        dead: Tid,
        key: Key,
        word: Option<u64>,
        out: Outs<'_, '_>,
    ) -> bool {
        let n = nd.0;
        let h = self.head_of(n, key);
        if h == 0 || n.node(h).owner() != dead {
            return false;
        }
        if word.is_some_and(|v| v & OWNER_MASK != dead) {
            self.dissolve(nd, h, out);
            return false;
        }
        self.end_all(nd, h, crate::futex::DIED, out);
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

    /// Take `who` out of its queue. True if it was queued.
    fn leave_queue<N: Nodes>(&mut self, n: &N, who: &FutexNode) -> bool {
        if !who.is_queued() {
            return false;
        }
        self.unlink(n, who.id());
        who.end_with(crate::futex::FREE);
        true
    }

    /// How many threads are queued (a leak counter for tests).
    pub fn len<N: Nodes>(&self, n: &N) -> usize {
        let mut count = 0usize;
        self.list
            .for_each(n, |_, _| count = count.saturating_add(1));
        count
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The structure's own consistency (PF1, the rings and the levels), for the model tests: the rings are whole, every record has an owner and its waiters
    /// donate to it, the ring is in priority order with first come first among equals, and the levels name the first node of each priority, in order.
    #[allow(clippy::large_stack_frames, clippy::arithmetic_side_effects)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests); INVARIANT: the sums are of counts of a bucket's own nodes
    pub fn audit<N: Nodes, G: Graph>(&self, n: &N, d: &G) -> Result<(), alloc::string::String> {
        use alloc::format;
        crate::futex::audit_list(&self.list, n, self.bucket, true)?;
        let mut h = self.list.first();
        while h != 0 {
            let hn = n.node(h);
            let owner = hn.owner();
            let mut cur = h;
            let mut last_prio = u8::MAX;
            let mut levels = alloc::vec::Vec::new();
            loop {
                let c = n.node(cur);
                if donate::target(d, c.tid()) != Some(owner) {
                    return Err(format!(
                        "PF1: waiter {} of {:?} does not donate to owner {owner}",
                        c.tid(),
                        c.key()
                    ));
                }
                if c.filed_prio() > last_prio {
                    return Err(format!("waiter {} is out of priority order", c.tid()));
                }
                let first_of_level =
                    cur == h || c.filed_prio() != n.node(c.key_prev()).filed_prio();
                if first_of_level != c.is_lvl() {
                    return Err(format!(
                        "waiter {} is wrong about starting a level",
                        c.tid()
                    ));
                }
                if c.is_lvl() {
                    levels.push(cur);
                }
                last_prio = c.filed_prio();
                cur = c.key_next();
                if cur == h {
                    break;
                }
            }
            // (the levels' own links)
            for (i, &l) in levels.iter().enumerate() {
                let ln = n.node(l);
                let want_next = levels.get(i + 1).copied().unwrap_or(0);
                let want_prev = if i == 0 {
                    0
                } else {
                    levels.get(i - 1).copied().unwrap_or(0)
                };
                if ln.lvl_next() != want_next || ln.lvl_prev() != want_prev {
                    return Err(format!(
                        "the levels of {:?} are not linked in order",
                        hn.key()
                    ));
                }
            }
            h = hn.next();
        }
        Ok(())
    }
}
