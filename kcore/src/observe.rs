//! Observers on each object, and the signal words stored with them (W-SPEC amendment of 2026-12-04, items 1, 2 and 5; OD277; WOB1).
//!
//! **What this is.** Each registry object holds a *stored* signal word and a list of **observers**: a thread waiting for a mask of signals (`Mask`; or
//! `Poller`, the `port_wait` kind that takes the baton), a `channel_call` waiting for the reply with a transaction id or its peer going (`Call`, found
//! through a map from `(channel end, transaction id)` so a reply wakes its caller without a look at the queue or at the other callers), and a port
//! binding (the object's own list of its bindings, `Slot::binds`, one entry per binding). A mutation stores the new word and notifies, **in the same
//! take** of the object's lock: thread observers whose mask the word now meets are removed and their ids collected; each binding tells its port, under
//! the port's `PORTQ` taken under the object's lock (the order allows it: `OBJ`, then `PORTQ`), which lists it (PQ1: first come, first listed) and is
//! itself settled. The wakes are **returned as a value**: the thread ids to wake and the ports whose ready lists changed, to be acted on after the
//! section's locks are let go.
//!
//! **Where the state is (OSP4 part 3).** Nothing a mutation, a registration or a forget touches is the registry's alone: the per-object lists are in the
//! slots (`OBJ`) and a port's in its `PORTQ`; the records are `Shared::recs`; the counts (`enabled`, `registered`, `lost`, the admitted threads and the
//! live ports) are atomics of [`ObsCounters`] in [`crate::object::Shared`]; and the answer a section collects into is the **caller's** ([`Answer`]). So
//! every one of these operations runs over a [`View`]: the slot cells, the shared part and the caller's answer, with no `&mut Registry`. The registry
//! keeps an answer of its own for its `&mut` paths (the cold ones, on the full path), and every `Registry` method here is a thin wrapper that makes a view
//! over it: one implementation.
//!
//! **Room is prepaid (KT9).** A thread is *admitted* once: a user thread is made with its wait record (`Shared::obs_take` and `obs_bind`, WN2), and
//! `obs_admit` (an R point, under `&mut Registry`, for the kernel's own thread and the host) also makes room in the registry's answers for every thread
//! admitted. A caller with an answer of its own makes its room **before it takes any lock** ([`Answer::fit`], from
//! the counts `Shared` publishes). Registering, forgetting, notifying and removing allocate nothing, except that a `Call` registration on the registry's
//! own path reserves its map entry under the lock (cold); on a view over a caller's answer it never allocates and answers [`Refused::Full`] when the map
//! has no room made (the full path then makes it).
//!
//! **The room of a caller's answer, and the bound.** A per-call answer is sized for the admitted threads and the live ports as they are when the caller
//! fits it, before any lock. A wake that still finds no room (a thread admitted on another hart since, or a thread woken, re-registered and woken again
//! within one call) is **never dropped**: its record goes on the answer's own **chain** ([`Answer::drain_wakes`]), linked through the record itself
//! (`obsrec::Cell`), so it takes no memory and no lock. A record is on one chain at most (a flag claims it); a second match before the delivery adds
//! nothing, and the thread is woken once, after both matches. The caller drains the chain after its locks, with the vector's wakes, reading each record's
//! thread then: a record retired and admitted again meanwhile gets a spurious wake, which every waiter tolerates. A port named in an answer is a hint
//! (the kernel wakes threads, not ports): one that finds no room is not named, which loses no wake. The handles a call removed from tables whose bindings
//! must end (`gone`) are at most [`MAX_MSG_HANDLES`] per hot call (a write's moved handles, or a failed read's handles taken back), and that room is
//! prepaid too.
//!
//! **Handle removal** (`View::handle_gone`) returns only the observers registered *through that handle*; a destroyed object returns all of its.
//!
//! **On in the kernel** (WOB2: `prealloc` turns it on). The registry observes only after `Registry::obs_enable` (the host tests' registries call it
//! themselves): every hook below is then one test of a flag.

use crate::chunkvec::ChunkVec;
use crate::fmap::{FMap, NoMem};
use crate::object::{Asserted, ObjId, Object, Registry, Shared, Shown, Slot, SlotCells};
use crate::obsrec::{ObsList, On, Rec, RecArena};
use abi::limits::MAX_MSG_HANDLES;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};
use falloc::Reserved;

/// A thread id as the kernel names it.
pub type Tid = u64;

pub(crate) const NIL: u32 = crate::obsrec::NIL;

/// How many answers may be outstanding (taken and not yet given back) at once: a section per hart, and the wakes of the last one.
const SPARES: usize = 8; // (at least; one more than the harts the machine was sized for, when that is more)

/// What an observer waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObsKind {
    /// Any of these signals on the object.
    Mask(u32),
    /// Any of these signals on the object, **READABLE meaning at least this many bytes** (D32: `(mask, min)`; `min` at least 1; a stream socket end's fill, `Shown::for_min`): a
    /// wait that carries its own byte count, so no wait writes the end's mark.
    Count(u32, u64),
    /// A `port_wait`: a thread that will take from the port when it wakes. It is filed in the port's buckets ([`PortWaiters`], IPF2), not on a list
    /// of observers, and woken by the port's rule ([`crate::portwait::wake_waiters`]; PW).
    Poller(u32),
    /// A `channel_call`'s wait for its call's reply (the call's id, which the call's record on the channel end is keyed by), or the peer going.
    Call(u64),
}

/// The priorities a port's waiters are filed under (0 to 63).
pub const PRIO_BUCKETS: usize = 64;

/// A record's bucket once its port's rule has woken it: it holds a **grant** (the unit reserved for it and its place among the port's woken), which
/// its thread uses by taking from the port or gives back ([`View::port_finish`]).
const GRANTED: u32 = PRIO_BUCKETS as u32;

/// A port's waiters (`port_wait`), under its `PORTQ`: one list per priority, **the last to file first**, a mask of the lists that hold any, and how
/// many of the ones woken have not taken yet. The records are the observers' own (fixed per thread, never freed), so filing allocates nothing.
pub struct PortWaiters {
    buckets: Buckets,
    inflight: u32,
}

/// The buckets hold a head only: a waiter is filed at the head and taken by its links, so no tail is ever needed.
struct Buckets {
    mask: u64,
    heads: [u32; PRIO_BUCKETS],
}

impl PortWaiters {
    pub(crate) fn new() -> PortWaiters {
        PortWaiters {
            buckets: Buckets {
                mask: 0,
                heads: [NIL; PRIO_BUCKETS],
            },
            inflight: 0,
        }
    }
}

/// What the registry's rule reads of a port (`Object::q_port`): its ready items, its concurrency limit (0: none) and its waiters.
pub struct PortRule<'a> {
    pub(crate) ready: usize,
    pub(crate) limit: u32,
    pub(crate) waiters: &'a mut PortWaiters,
}

impl Buckets {
    /// `rec` at the head of priority `p`'s list: it is now the most recent of that priority. The caller holds `PORTQ`.
    #[allow(clippy::indexing_slicing)] // INVARIANT: p < PRIO_BUCKETS (clamped by every caller)
    fn push(&mut self, recs: &RecArena, rec: u32, p: u32) {
        let head = self.heads[p as usize];
        recs.set_prev(rec, NIL);
        recs.set_next(rec, head);
        if head != NIL {
            recs.set_prev(head, rec);
        }
        self.heads[p as usize] = rec;
        recs.set_bucket(rec, p);
        self.mask |= 1u64 << p;
    }

    /// `f` on bucket `p`'s list as an observer list (its tail unused), the head and the mask brought up to date after. Nothing for a `p` that is no
    /// bucket.
    fn with<R>(&mut self, p: u32, f: impl FnOnce(&mut ObsList) -> R) -> Option<R> {
        let head = self.heads.get_mut(p as usize)?;
        let mut list = ObsList {
            head: *head,
            tail: NIL,
        };
        let r = f(&mut list);
        *head = list.head;
        if list.head == NIL {
            self.mask &= !(1u64 << p);
        }
        Some(r)
    }

    /// `rec` (whose links are `prev` and `next`) out of bucket `p`'s list, **still registered** (a refile moves it: its thread must not read it as
    /// woken meanwhile).
    fn remove(&mut self, recs: &RecArena, p: u32, prev: u32, next: u32) {
        self.with(p, |list| {
            if prev != NIL {
                recs.set_next(prev, next);
            } else {
                list.head = next;
            }
            if next != NIL {
                recs.set_prev(next, prev);
            }
        });
    }

    /// `f` on each list that holds any record.
    fn each(&mut self, mut f: impl FnMut(&mut ObsList)) {
        let mut mask = self.mask;
        while mask != 0 {
            let p = mask.trailing_zeros();
            mask &= mask.wrapping_sub(1);
            self.with(p, &mut f);
        }
    }
}

/// The waiters as the rule sees them: the best is the head of the highest non-empty bucket.
struct Woken<'a, 'o> {
    obs: &'a mut Obs<'o>,
    buckets: &'a mut Buckets,
    of: ListOf,
}

impl<T: Object> Shared<T> {
    /// Is record `rec` filed at a port now? No lock (as [`View::listed_now`]).
    pub fn port_waiting(&self, rec: u32) -> bool {
        let waiting = self
            .recs
            .get(rec)
            .and_then(|r| r.on)
            .is_some_and(|on| matches!(on.kind, ObsKind::Poller(_)));
        if !waiting {
            RecArena::unlisted_fence();
        }
        waiting
    }

    /// The effective priority of record `rec`'s thread changed (the caller has published it; it may hold locks under which `PORTQ` may not be taken):
    /// if the record is filed at a port, it goes on `hart`'s list, to be refiled with no lock held ([`View::port_refile_next`]). Interrupts off.
    /// Whether it is filed: the caller brings its hart to a point where the list is drained.
    pub fn port_priority_changed(
        &self,
        hooks: &crate::portwait::PortHooks,
        hart: usize,
        rec: u32,
    ) -> bool {
        // (the other side of `port_waiter_register`'s fence)
        if !cfg!(feature = "fault-port-priority-no-fence") {
            crate::sync::fence(crate::sync::Ordering::SeqCst);
        }
        if !self.port_waiting(rec) {
            return false;
        }
        if let Some(head) = hooks.refile_head(hart) {
            self.recs.refile_push(rec, head);
        }
        true
    }
}

impl crate::portwait::WaiterSet for Woken<'_, '_> {
    fn is_empty(&self) -> bool {
        self.buckets.mask == 0
    }

    fn wake_best(&mut self) -> bool {
        let Some(p) = 63u32.checked_sub(self.buckets.mask.leading_zeros()) else {
            return false;
        };
        let (obs, of) = (&mut *self.obs, self.of);
        let woken = self.buckets.with(p, |list| {
            let head = list.head;
            // (granted before it is unlinked: the unlink's store is what the waiter's look with no lock pairs with)
            obs.recs.set_bucket(head, GRANTED);
            let thread = obs.recs.thread(head)?;
            obs.unregister_in(list, None, head, of)?;
            obs.collect(head, thread);
            Some(())
        });
        woken.flatten().is_some()
    }
}

/// The port's rule, its `PORTQ` held: wake the best waiters for the work and the room there is.
fn port_rule<T: Object>(cells: &dyn SlotCells<T>, obs: &mut Obs<'_>, q: &mut T::Q, port: ObjId) {
    let Some(PortRule {
        ready,
        limit,
        waiters,
    }) = T::q_port(q)
    else {
        return;
    };
    let PortWaiters { buckets, inflight } = waiters;
    let mut set = Woken {
        obs,
        buckets,
        of: ListOf {
            index: port.index(),
            q: true,
        },
    };
    if limit == 0 {
        crate::portwait::wake_waiters(None, ready, inflight, &mut set);
    } else {
        cells.aux(port.index(), &mut |a| {
            crate::portwait::wake_waiters(Some((&a.port, port.gen())), ready, inflight, &mut set)
        });
    }
}

/// The handle an observer waits through: the identity of the table and the handle's value (`HandleTable::id`, `Handle.0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Via {
    pub table: u64,
    pub handle: u64,
}

impl Via {
    /// A wait made with no handle (a kernel thread's): no handle removal reaches it.
    pub const NONE: Via = Via {
        table: 0,
        handle: 0,
    };
}

/// The tag a `channel_call` request carries from the caller to the reader (CALL2, OD421): the calling thread, that thread's number for the call (DC1: it names
/// this call among the thread's, so that a request left queued by an earlier call, read later, is not mistaken for the live one) and the call's **reply id**,
/// which the kernel issued for it on the caller's end and the reader is given by its read. The kernel never reads the request's bytes for any of this.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CallTag {
    pub tid: Tid,
    pub call_no: u64,
    pub id: u64,
}

/// What a live call is at: its request still in the server's queue, read by the server, or answered.
pub enum CallState {
    /// The request is in the server's queue as the message `serial`.
    Queued { serial: u64 },
    /// A read took the request: the call may be answered. The thread that read it (`reader`; 0: not known) is lent the caller's priority (DC1) until the reply, and
    /// again when a parked call is resumed (CALL3).
    Read { reader: Tid },
    /// The server's reply is staged here (in `CallRec::reply`), **not in any queue**, charged to the caller's end's job as queued data is. A read of it in
    /// progress holds it (`Message::is_held`).
    Replied,
    /// The reply was taken (a read of it took it out of the record, to be copied out and published): the call may not be answered again. The record goes with
    /// the call's end.
    Done,
}

/// A call's record on the **caller's** end (CALL2, OD421), made in the same hold of the pair's locks that queues the request and removed when the call ends.
/// It is the one place a reply goes to and the one thing a waiter waits for: one record, one waiter.
pub struct CallRec {
    /// The calling thread, and its number for the call (the donation graph's).
    pub tid: Tid,
    pub call_no: u64,
    pub state: CallState,
    /// The staged reply, when `state` is `Replied` (else an empty message, no allocation). Kept in place and swapped in and out, never moved through a frame (a
    /// message is a hundred bytes: KT13).
    pub(crate) reply: crate::ipc::Message,
    /// The observer record that waits for the reply (`NIL`: none registered now); the reply wakes it in the same hold that stages the reply.
    pub(crate) waiter: u32,
    /// The handle the call was made through (CALL3: closing it abandons the call while it is parked).
    pub(crate) via: Via,
    /// The call is **parked** (CALL3): its caller was interrupted after the server began to read the request, or failed to copy the reply out, and left the call
    /// to be resumed (`channel_call_resume`). A parked record has no waiter, is on its end's list of parked calls (`pprev`, `pnext`: ids, 0 for none) and is
    /// abandoned with its thread or its handle.
    pub(crate) parked: bool,
    /// Was the call ever parked? Then its request was read (a one-section read that failed put it back, which makes the record `Queued` again), and no later interrupt
    /// withdraws it: it parks again.
    pub(crate) claimed: bool,
    pub(crate) pprev: u64,
    pub(crate) pnext: u64,
}

impl CallRec {
    /// A record for a call just sent, its request queued as `serial`.
    pub fn new(tid: Tid, call_no: u64, serial: u64, via: Via) -> CallRec {
        CallRec {
            tid,
            call_no,
            state: CallState::Queued { serial },
            reply: crate::ipc::Message::empty(),
            waiter: NIL,
            via,
            parked: false,
            claimed: false,
            pprev: 0,
            pnext: 0,
        }
    }

    /// Did a read of the request mark the call, and is it still unanswered (a reply is accepted)?
    pub fn is_read(&self) -> bool {
        matches!(self.state, CallState::Read { .. })
    }

    /// Is the call parked (CALL3)?
    pub fn is_parked(&self) -> bool {
        self.parked
    }

    /// The reply staged here, if any.
    pub fn reply(&self) -> Option<&crate::ipc::Message> {
        matches!(self.state, CallState::Replied).then_some(&self.reply)
    }

    /// Is a reply staged here that no read of it holds (what a waiter is woken for)?
    pub fn replied(&self) -> bool {
        self.reply().is_some_and(|m| !m.is_held())
    }
}

/// What ending a call leaves to give back ([`View::call_remove`]): a staged reply's charge and the reply itself (an empty message when none was staged: its bytes are
/// freed, and its handle entries given back, **after** the end's lock is let go), and the end's job.
pub struct CallEnded {
    pub cost: usize,
    pub reply: crate::ipc::Message,
    pub job: Option<crate::job::JobId>,
    /// Remove the record only if it is **parked** at the take (an abandon by a handle close must not end a call a resume took back in between: CALL3).
    pub parked_only: bool,
}

impl CallEnded {
    /// Nothing ended yet: what [`View::call_remove`] fills.
    pub fn new() -> CallEnded {
        CallEnded {
            cost: 0,
            reply: crate::ipc::Message::empty(),
            job: None,
            parked_only: false,
        }
    }
}

impl Default for CallEnded {
    fn default() -> Self {
        CallEnded::new()
    }
}

/// A channel end's calls, by reply id (OSP4 phase 2: in the end's own body, under its lock, `Object::call_map`; it goes with the end). Beside the records it keeps
/// the **list of the parked calls** (CALL3: an intrusive doubly linked list of ids through the records, so a handle's close and a thread's exit find the parked calls
/// and no others, and an end with none parked costs a load) and the **count of the records that hold a staged reply** (`replied`, so that a destruction with none
/// staged walks nothing).
pub struct CallMap {
    map: FMap<u64, CallRec>,
    parked_head: u64,
    parked_n: u32,
    replied: u32,
}

impl CallMap {
    /// No call, nothing allocated.
    pub const fn new() -> CallMap {
        CallMap {
            map: FMap::new(),
            parked_head: 0,
            parked_n: 0,
            replied: 0,
        }
    }

    /// The parked calls of this end.
    pub fn parked(&self) -> usize {
        self.parked_n as usize
    }

    /// The records holding a staged reply (state `Replied`, whether or not a read holds it).
    pub fn replied_count(&self) -> usize {
        self.replied as usize
    }

    /// A reply was staged in a record, or put back into one.
    pub(crate) fn replied_add(&mut self) {
        self.replied = self.replied.saturating_add(1);
    }

    /// A staged reply left its record (taken, or the record ended).
    pub(crate) fn replied_sub(&mut self) {
        self.replied = self.replied.saturating_sub(1);
    }

    /// The first parked call's id (0: none), then each next through [`CallMap::next_parked`].
    pub fn first_parked(&self) -> u64 {
        self.parked_head
    }

    /// The parked call after `id` on the list (0: the end).
    pub fn next_parked(&self, id: u64) -> u64 {
        self.map.get(&id).map_or(0, |r| r.pnext)
    }

    /// Record `id` is parked: at the head of the list. Nothing changes for an id that is not a record or is parked already.
    pub(crate) fn park_link(&mut self, id: u64) {
        let head = self.parked_head;
        match self.map.get_mut(&id) {
            Some(r) if !r.parked => {
                r.parked = true;
                r.claimed = true;
                r.pprev = 0;
                r.pnext = head;
            }
            _ => return,
        }
        if let Some(h) = self.map.get_mut(&head) {
            h.pprev = id;
        }
        self.parked_head = id;
        self.parked_n = self.parked_n.saturating_add(1);
    }

    /// Record `id` is parked no more: off the list. Nothing changes for an id that is not a parked record.
    pub(crate) fn park_unlink(&mut self, id: u64) {
        let (p, n) = match self.map.get_mut(&id) {
            Some(r) if r.parked => {
                r.parked = false;
                (core::mem::take(&mut r.pprev), core::mem::take(&mut r.pnext))
            }
            _ => return,
        };
        if p != 0 {
            if let Some(r) = self.map.get_mut(&p) {
                r.pnext = n;
            }
        } else {
            self.parked_head = n;
        }
        if n != 0 {
            if let Some(r) = self.map.get_mut(&n) {
                r.pprev = p;
            }
        }
        self.parked_n = self.parked_n.saturating_sub(1);
    }

    /// The end's own audit: the list is the records that say they are parked, in a chain with no break, and the count of staged replies is the walk's.
    pub fn audit(&self) -> Result<(), alloc::string::String> {
        let walked = self.map.values().filter(|r| r.parked).count();
        if walked != self.parked_n as usize {
            return Err("a channel's count of parked calls is not the walk's".into());
        }
        let (mut n, mut prev, mut cur) = (0usize, 0u64, self.parked_head);
        while cur != 0 {
            let Some(r) = self.map.get(&cur) else {
                return Err("a channel's list of parked calls names no record".into());
            };
            if !r.parked || r.pprev != prev {
                return Err("a channel's list of parked calls is broken".into());
            }
            (prev, cur) = (cur, r.pnext);
            n = n.saturating_add(1);
            if n > self.parked_n as usize {
                return Err("a channel's list of parked calls is longer than its count".into());
            }
        }
        if n != walked {
            return Err("a channel's list of parked calls does not reach every parked call".into());
        }
        let replied = self
            .map
            .values()
            .filter(|r| matches!(r.state, CallState::Replied))
            .count();
        if replied != self.replied as usize {
            return Err("a channel's count of staged replies is not the walk's".into());
        }
        Ok(())
    }
}

impl Default for CallMap {
    fn default() -> Self {
        CallMap::new()
    }
}

impl CallMap {
    /// The record of call `id`, to change its state or fields. (Only this: making and removing a record are `CallMap`'s own methods, which keep the list of parked
    /// calls and the count of staged replies; the map's `insert`, `remove` and `discard` are not reachable from outside.)
    pub fn get_mut(&mut self, id: &u64) -> Option<&mut CallRec> {
        self.map.get_mut(id)
    }

    /// Every record, to change (the staged replies' handles are popped: the walk is guarded by `replied_count`).
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut CallRec> {
        self.map.values_mut()
    }

    /// Room for `n` more records (made on the registry's own path, before the take that makes one).
    pub fn reserve(&mut self, n: usize) -> Result<(), crate::fmap::NoMem> {
        self.map.reserve(n)
    }

    /// The record for a call, made in a room that was reserved.
    pub fn insert_reserved(
        &mut self,
        id: u64,
        rec: CallRec,
    ) -> Result<Option<CallRec>, crate::fmap::NoMem> {
        self.map.insert_reserved(id, rec)
    }

    /// The record of `id` dropped with nothing to give back: off the list of parked calls too. (A staged reply is not dropped here: `remove_call_in` swaps it out first.)
    pub(crate) fn discard(&mut self, id: &u64) {
        self.park_unlink(*id);
        self.map.discard(id);
    }
}

impl core::ops::Deref for CallMap {
    type Target = FMap<u64, CallRec>;
    fn deref(&self) -> &Self::Target {
        &self.map
    }
}

/// What a call's request asks of the take that queues it: the caller (a thread and its number for the call), and the observer record that is to wait for the reply
/// (registered in that same take, on the caller's end, through the handle `via`; `None`: no registration is made, the caller registers when it sleeps).
#[derive(Clone, Copy, Debug)]
pub struct CallStart {
    pub tid: Tid,
    pub call_no: u64,
    pub rec: Option<u32>,
    pub via: Via,
}

/// What a mutation (or a section of them) asks the caller to do once the locks are let go: the threads to wake, by id, and the ports whose ready list
/// changed (their waiters are to be considered, W-SPEC item 4). Handed out by `Registry::take_notify` and given back by `recycle_notify`, so that the
/// next section allocates nothing.
#[derive(Default)]
pub struct Notify {
    pub threads: ChunkVec<Tid>,
    pub ports: ChunkVec<ObjId>,
}

impl Notify {
    pub fn is_empty(&self) -> bool {
        self.threads.is_empty() && self.ports.is_empty()
    }
}

/// The counts of the observers that every hart reads and moves with no `&mut Registry` (OSP4 part 3): kept in [`Shared`]. `registered` is exact (the audit
/// compares it with the lists): it moves under the lock of the list a record joins or leaves.
#[derive(Default)]
pub struct ObsCounters {
    /// The registry observes (`obs_enable`).
    on: AtomicBool,
    /// Records on a list now.
    registered: AtomicUsize,
    /// A wake that found no room in the registry's own answer (a defect: the audit reads it).
    lost: AtomicU32,
    /// Threads admitted (the room a caller's answer makes for thread ids).
    threads: AtomicUsize,
    /// Live ports (the room a caller's answer makes for ports).
    ports: AtomicUsize,
    /// The live ports the registry's own answer and every spare have room to name (OSP5): a port made with no `OBJ0` counts itself only below it
    /// ([`ObsCounters::port_made`]); the full path makes more room (`Registry::obs_port_made`).
    port_room: AtomicUsize,
}

impl<T: Object> Shared<T> {
    /// The signal word a match wrote into record `rec` and nobody has taken (OLF5, SYSCALLS.md `object_wait`: the word that ended the wait, whatever
    /// the signal is now). Read by the record's own thread, with no lock: once it has seen the record unregistered (`View::forget`), no later mutation
    /// can write it.
    pub fn obs_matched(&self, rec: u32) -> Option<u32> {
        Some(self.recs.matched(rec)).filter(|&w| w != 0)
    }

    /// [`Shared::obs_matched`], taken: the word is gone from the record.
    pub fn obs_take_matched(&self, rec: u32) -> Option<u32> {
        Some(self.recs.take_matched(rec)).filter(|&w| w != 0)
    }

    /// Admit a thread (ORG2, K22, pair P14): [`Shared::obs_take`] and [`Shared::obs_bind`] in one. `NoMem` when every record is in use (the kernel's
    /// table is sized at boot for the thread backstop and never grows; the host tests size theirs).
    pub fn obs_admit(&self, thread: Tid) -> Result<u32, NoMem> {
        let rec = self.obs_take().ok_or(NoMem)?;
        self.obs_bind(rec, thread);
        Ok(rec)
    }

    /// A free record, taken off the stack for a thread that has no id yet (WN2: a user thread is made with its record): one compare-and-swap on the
    /// stack's head, no lock, no map. It names no thread until [`Shared::obs_bind`]. `None` when every record is in use.
    pub fn obs_take(&self) -> Option<u32> {
        self.recs.pop_free()
    }

    /// The record [`Shared::obs_take`] gave is `thread`'s: its state made fresh, the admitted count up. Stores to a record nobody else holds.
    pub fn obs_bind(&self, rec: u32, thread: Tid) {
        self.recs.set(rec, Rec::fresh(thread));
        self.recs.set_matched(rec, 0);
        self.obs_counters().threads.fetch_add(1, Relaxed);
    }

    /// [`Shared::obs_take`] under a guard that gives the record back if it is dropped before it is bound (a thread that was refused).
    pub fn obs_hold(&self) -> Option<ObsHold<'_, T>> {
        let rec = self.obs_take()?;
        Some(ObsHold { shared: self, rec })
    }

    /// Retire the thread of record `rec` (not registered: `ObjsCx::obs_retire_rec` forgets first): the record is fresh and free, the count down, and the
    /// index goes back on the stack. A record that is free already is left alone. One that is on an answer's chain stays on it (its flag and link are
    /// not part of the record's state): the drain wakes whoever has the record then, or nobody.
    pub fn obs_retire(&self, rec: u32) {
        if self.recs.thread(rec).is_none_or(|t| t == u64::MAX) {
            return;
        }
        self.recs.set(rec, Rec::fresh(u64::MAX));
        sat_dec(&self.obs_counters().threads);
        self.recs.push_free(rec);
    }
}

/// A wait record taken for a thread that is not yet made ([`Shared::obs_hold`]): dropped, it goes back on the free stack; [`ObsHold::keep`] hands
/// the index to the thread's record, which binds it where the id is known ([`Shared::obs_bind`]) and retires it at the thread's end.
pub struct ObsHold<'a, T: Object> {
    shared: &'a Shared<T>,
    rec: u32,
}

impl<T: Object> ObsHold<'_, T> {
    /// The index, which is no longer given back.
    pub fn keep(self) -> u32 {
        let rec = self.rec;
        core::mem::forget(self);
        rec
    }
}

impl<T: Object> Drop for ObsHold<'_, T> {
    fn drop(&mut self) {
        self.shared.recs.push_free(self.rec);
    }
}

impl ObsCounters {
    /// A copy, for a grown table (while the registry is the only owner).
    pub(crate) fn copy(&self) -> ObsCounters {
        ObsCounters {
            on: AtomicBool::new(self.on.load(Relaxed)),
            registered: AtomicUsize::new(self.registered.load(Relaxed)),
            lost: AtomicU32::new(self.lost.load(Relaxed)),
            threads: AtomicUsize::new(self.threads.load(Relaxed)),
            ports: AtomicUsize::new(self.ports.load(Relaxed)),
            port_room: AtomicUsize::new(self.port_room.load(Relaxed)),
        }
    }

    /// Is the registry observing?
    pub fn on(&self) -> bool {
        self.on.load(Relaxed)
    }

    /// Records on a list now.
    pub fn registered(&self) -> usize {
        self.registered.load(Relaxed)
    }

    /// Threads admitted and live ports: the room a caller's answer makes ([`Answer::fit`]).
    pub fn room(&self) -> (usize, usize) {
        (self.threads.load(Relaxed), self.ports.load(Relaxed))
    }

    /// A port made with no `&mut Registry` (OSP5): the live ports go up by one if the registry's answers already have room to name one more
    /// (`port_room`), in one compare-and-swap. False, and nothing changed, when they have not (or the registry does not observe: then nothing is
    /// counted and true): the full path makes the room (`Registry::obs_port_made`).
    pub(crate) fn port_made(&self) -> bool {
        if !self.on() {
            return true;
        }
        let room = self.port_room.load(Relaxed);
        let mut n = self.ports.load(Relaxed);
        loop {
            let Some(t) = n.checked_add(1).filter(|&t| t <= room) else {
                return false;
            };
            match self.ports.compare_exchange_weak(n, t, Relaxed, Relaxed) {
                Ok(_) => return true,
                Err(m) => n = m,
            }
        }
    }

    /// A port was destroyed (the room of the answers follows the live ports).
    pub(crate) fn port_gone(&self) {
        if self.on() {
            sat_dec(&self.ports);
        }
    }
}

/// The answer a section collects into: the threads to wake and the ports that changed ([`Notify`]), and the handles removed from tables whose bindings must end (`gone`: ended later on the full path by
/// `ipc::end_bindings_made_through`). The registry keeps one (`own`: its paths are the cold ones, on the full path); a hot call brings its own, fitted
/// before any lock ([`Answer::fit`]).
pub struct Answer {
    pub(crate) notify: Notify,
    gone: ChunkVec<(ObjId, u64, u64)>,
    /// The registry's own answer: a `Call` entry may be reserved under the lock, and the wake vector grows by one before a wake goes on the chain.
    own: bool,
    /// The chain of the records whose wakes found no room in `notify.threads`, in arrival order, linked through the records (NIL: none). This answer's
    /// own until [`Answer::drain_wakes`].
    wake_head: u32,
    wake_tail: u32,
    /// A removed handle's binding note found no room (a defect: the room is prepaid).
    gone_short: u32,
    /// A `channel_call`'s request to queue (CALL2): the calling thread and its number for the call, and the observer record that waits for the reply with the
    /// handle it waits through. The next [`View::with_pair_settled`] whose mutation queues the request makes the call's record on the **peer** slot (the
    /// caller's end) in that take, and registers the wait there, so the reply, which can only follow the request, finds both (PK1). The mutation made the room
    /// in the end's map (`SettleCx::may_grow`, or `FMap::has_room`).
    pub(crate) call: Option<CallStart>,
    /// Whether that registration was made (false: no observer record was named, or the mutation changed nothing).
    pub(crate) call_registered: bool,
    /// The reply id the request's take issued (0: none, the take refused or the request is no call's), read by the caller of the take.
    pub(crate) call_id: u64,
    /// References the call holds and could not give back (a hot read whose copy failed after its channel end was destroyed: the message it would put
    /// its handles back into is gone), for the full path to release (`Registry::release`, which may destroy). Room for `MAX_MSG_HANDLES`, prepaid.
    release: ChunkVec<ObjId>,
    /// AVR1: a read took a message from the user end of a pager's request channel that carried the flush mark: the pager's slot plus one, to flush after the
    /// call's locks (`Answer::take_flush`). Kept by `clear` (a wake's delivery clears the answer before the call ends).
    flush: u32,
    /// The thread that makes this call's reads (CALL3): a read that takes a `channel_call` request records it in the call's record (`CallState::Read`), so that a
    /// resumed call lends its priority to it again. Set by the call's entry for a `channel_read`; 0 (the default) means no thread is known.
    reader: Tid,
    /// Whether there is room for the notes a `channel_call`'s reply take can make (WN6).
    room: ReplyRoom,
    /// A reply's take was refused for that room (WN6): [`Answer::take_refused`] reads it.
    refused: bool,
}

/// What an answer has for the notes of a reply's take (WN6): up to `MAX_MSG_HANDLES` removed handles and references.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyRoom {
    /// The room is there, or is made as it is needed (a caller's own answer, a section fitted for its call).
    Made,
    /// The section gave its room back for a sleep ([`Section::idle`]) and has not been fitted since: only a reply with no handle is taken.
    Given,
    /// A thread's own section: room for four notes, so only a reply with no handle is taken on it (it needs none, WN8).
    Own,
}

impl ReplyRoom {
    /// Whether a reply with `handles` handles may be taken: a take can make a note and a reference for each, and no note may find no room.
    pub(crate) fn takes(self, handles: usize) -> bool {
        match self {
            ReplyRoom::Made => true,
            ReplyRoom::Given | ReplyRoom::Own => handles == 0,
        }
    }
}

/// An answer's buffers apart from it: what a call that sleeps over a caller's answer hands to whoever collects next on the hart
/// ([`Answer::take_room`]). The wake vector has a place for every thread of the system, so a sleeper that kept it would make the heap
/// grow with the square of the threads.
pub struct Room {
    notify: Notify,
    gone: ChunkVec<(ObjId, u64, u64)>,
    release: ChunkVec<ObjId>,
}

impl Default for Answer {
    fn default() -> Self {
        Answer::new()
    }
}

impl Answer {
    /// An empty answer of a caller's (its room is made by [`Answer::fit`]).
    pub fn new() -> Answer {
        Answer {
            notify: Notify::default(),
            gone: ChunkVec::new(),
            own: false,
            wake_head: NIL,
            wake_tail: NIL,
            gone_short: 0,
            call: None,
            call_registered: false,
            call_id: 0,
            release: ChunkVec::new(),
            room: ReplyRoom::Made,
            refused: false,
            flush: 0,
            reader: 0,
        }
    }

    /// The thread whose `channel_read` this call is (CALL3): what a call request it takes records as its reader.
    pub fn set_reader(&mut self, tid: Tid) {
        self.reader = tid;
    }

    /// The reader set by [`Answer::set_reader`] (0: none).
    pub fn reader(&self) -> Tid {
        self.reader
    }

    /// An answer with a fixed room, made once and never fitted again: `threads` wakes, and `ports` ports named (the external-interrupt
    /// path's, one per hart, made at boot: OSP5 item 4). A wake past the room puts its observer's record on the answer's chain, so none is lost
    /// and nothing is allocated where an interrupt runs (X8). No room for removed handles or releases: a fire removes no handle.
    pub fn with_room(threads: usize, ports: usize) -> Result<Answer, NoMem> {
        let mut a = Answer::new();
        fit(&mut a.notify, threads, ports)?;
        Ok(a)
    }

    fn registry_own() -> Answer {
        Answer {
            own: true,
            ..Answer::new()
        }
    }

    /// Room for every wake a call can collect (an R point, **before any lock**: it allocates only to grow): a thread id for every admitted thread, a
    /// port for every live port, and `MAX_MSG_HANDLES` removed handles. See the module comment for what happens when the counts move
    /// meanwhile.
    pub fn fit<T: Object>(&mut self, shared: &Shared<T>) -> Result<(), NoMem> {
        let (t, p) = shared.obs_counters().room();
        fit(&mut self.notify, t, p)?;
        self.gone
            .try_reserve(MAX_MSG_HANDLES.saturating_sub(self.gone.len()))?;
        self.release
            .try_reserve(MAX_MSG_HANDLES.saturating_sub(self.release.len()))?;
        Ok(())
    }

    /// Has the answer any buffer?
    fn has_room(&self) -> bool {
        self.notify.threads.capacity() != 0
            || self.notify.ports.capacity() != 0
            || self.gone.capacity() != 0
            || self.release.capacity() != 0
    }

    /// The answer's buffers, taken out for the call's sleep: the answer that is left holds no heap, and what it collects goes on the chain. `None`
    /// when there is none, or there is something collected to act on. A reply with handles is not taken on what is left ([`ReplyRoom::Given`])
    /// until a [`refit`](Self::refit). The ports named are a hint and are dropped. Allocates nothing.
    pub fn take_room(&mut self) -> Option<Room> {
        if !self.has_room()
            || !self.notify.threads.is_empty()
            || !self.gone.is_empty()
            || !self.release.is_empty()
        {
            return None;
        }
        self.notify.ports.clear();
        self.room = ReplyRoom::Given;
        Some(Room {
            notify: core::mem::take(&mut self.notify),
            gone: core::mem::take(&mut self.gone),
            release: core::mem::take(&mut self.release),
        })
    }

    /// Buffers [`take_room`](Self::take_room) took, given to an answer that has none; one that has its own gives them back. Allocates nothing.
    pub fn put_room(&mut self, r: Room) -> Option<Room> {
        if self.has_room() {
            return Some(r);
        }
        self.notify = r.notify;
        self.gone = r.gone;
        self.release = r.release;
        None
    }

    /// [`fit`](Self::fit) for a caller's answer that may have given its room: it takes replies with handles again.
    ///
    /// # Errors
    /// `NoMem` when the heap has no room.
    pub fn refit<T: Object>(&mut self, shared: &Shared<T>) -> Result<(), NoMem> {
        self.fit(shared)?;
        self.room = ReplyRoom::Made;
        Ok(())
    }

    /// A pager to flush (its slot plus one), noted by the read that made room in its request channel.
    pub(crate) fn set_flush(&mut self, pager: u32) {
        self.flush = pager;
    }

    /// The pager to flush now (its slot plus one; 0: none), taken: the caller flushes it with no lock held.
    pub fn take_flush(&mut self) -> u32 {
        core::mem::take(&mut self.flush)
    }

    /// The room a reply's take finds here (WN6).
    pub(crate) fn reply_room(&self) -> ReplyRoom {
        self.room
    }

    /// A reply's take was refused for want of room (WN6).
    pub(crate) fn note_refused(&mut self) {
        self.refused = true;
    }

    /// Whether a reply's take was refused for want of room since [`Answer::clear_refused`] (WN6): the call is not to be kept for it yet, the kernel
    /// makes the room once first.
    pub fn take_refused(&self) -> bool {
        self.refused
    }

    /// The refusal is acted on.
    pub fn clear_refused(&mut self) {
        self.refused = false;
    }

    /// The references the call could not give back, for the full path to release (`Registry::release`).
    pub fn release(&self) -> &ChunkVec<ObjId> {
        &self.release
    }

    /// Take one reference for the full path to release off the list (`Registry::release_owed_later`).
    pub(crate) fn pop_release(&mut self) -> Option<ObjId> {
        self.release.pop()
    }

    /// A reference for the full path to release (room prepaid; a note that finds none is counted with the removed handles' notes, a defect).
    pub(crate) fn push_release(&mut self, obj: ObjId) {
        if self.release.len() < self.release.capacity()
            || (self.own && self.release.try_reserve(1).is_ok())
        {
            self.release.try_push(obj).reserved();
        } else {
            debug_assert!(false, "a reference to release found no room");
            self.gone_short = self.gone_short.saturating_add(1);
        }
    }

    /// Does the full path have anything to do after this call (bindings to end, references to release)?
    pub fn needs_full_after(&self) -> bool {
        !self.gone.is_empty() || !self.release.is_empty()
    }

    /// The threads to wake.
    pub fn threads(&self) -> &ChunkVec<Tid> {
        &self.notify.threads
    }

    /// The ports whose ready lists changed (a hint).
    pub fn ports(&self) -> &ChunkVec<ObjId> {
        &self.notify.ports
    }

    /// The handles removed whose bindings must end at the call's end (ORG1, K7: `user::call_end` runs `ipc::end_bindings_made_through` over them).
    pub fn gone(&self) -> &ChunkVec<(ObjId, u64, u64)> {
        &self.gone
    }

    /// The notes of the removed handles, taken out (the answer keeps no room: the registry's own answer, which grows on demand, and the sections that pay
    /// for the bindings' end, which allocate).
    pub fn take_gone(&mut self) -> ChunkVec<(ObjId, u64, u64)> {
        core::mem::take(&mut self.gone)
    }

    /// Give the notes' buffer back, emptied, after the bindings ended: the section keeps its room for the next call (a buffer taken and dropped would leave the
    /// answer with none until the next admission fitted it again). Kept only while the answer holds no notes of its own.
    pub fn put_gone(&mut self, mut notes: ChunkVec<(ObjId, u64, u64)>) {
        if self.gone.is_empty() {
            notes.clear();
            self.gone = notes;
        }
    }

    /// Forget the notes (the call's end has ended the bindings), keeping the room for the next call.
    pub fn clear_gone(&mut self) {
        self.gone.clear();
    }

    /// The wakes that found no room in the vector: each chained record's thread is given to `f`, in arrival order, and the chain is empty afterwards.
    /// Called after the caller's locks, after the vector's wakes. The record's thread is read here, not at the match, and its flag is cleared first, so
    /// a match made from now on is chained anew. A record with no thread (retired since) wakes nobody.
    ///
    /// **A chain is its answer's alone**: a later match of one of its records, by any section, leaves the wake to this drain. So an answer with a
    /// non-empty chain crosses no preemption point, window or sleep (a preempted owner would hold another thread's wake with nobody to inherit its
    /// priority): a caller whose section runs with interrupts on turns them off from the collection to the end of the drain.
    pub fn drain_wakes(&mut self, recs: &RecArena, f: &mut dyn FnMut(Tid)) {
        let mut i = core::mem::replace(&mut self.wake_head, NIL);
        self.wake_tail = NIL;
        while i != NIL {
            let next = recs.wake_unchain(i);
            if let Some(t) = recs.thread(i).filter(|&t| t != u64::MAX) {
                f(t);
            }
            i = next;
        }
    }

    /// The threads named so far are forgotten (they were woken: what the answer collects next is the next wakes').
    pub fn clear_threads(&mut self) {
        self.notify.threads.clear();
    }

    /// Notes of removed handles that found no room (zero in a correct kernel).
    pub fn gone_short(&self) -> u32 {
        self.gone_short
    }

    /// Give the room that scales with the threads and ports back (a call about to sleep holds none: with a thousand threads asleep in calls each holding room
    /// for a thousand, the room would be a million entries). Only an answer with nothing collected gives it up.
    pub fn shrink_room(&mut self) {
        if self.notify.is_empty() {
            self.notify = Notify::default();
        }
        // (the room for removed-handle notes and references owed, which a section's call refits when it has a reply to take, WN6, `Section::fit_call`: a sleeper holds only the section itself)
        if self.gone.is_empty() {
            self.gone = ChunkVec::default();
        }
        if self.release.is_empty() {
            self.release = ChunkVec::default();
        }
    }

    /// Empty it for the next call (its room stays).
    pub fn clear(&mut self) {
        self.notify.threads.clear();
        self.notify.ports.clear();
        self.gone.clear();
        self.release.clear();
        // (the chain is not reset: its records would stay claimed, and no later wake of theirs could be chained)
        debug_assert!(
            self.wake_head == NIL,
            "an answer cleared with wakes on its chain"
        );
    }

    /// Anything to act on?
    pub fn is_empty(&self) -> bool {
        self.notify.is_empty() && self.gone.is_empty() && self.wake_head == NIL && self.flush == 0
    }
}

/// The removed-handle notes a section's answer has room for: the handles one slice of a teardown closes (`TEARDOWN_HANDLES`, SCHED-SMP-SPEC X4).
pub const SECTION_GONE: usize = 256;

/// The notes [`Section::fit_notes`] makes room for: under one frame of them (a request of the reserve's is at most that).
pub const RESERVE_NOTES: usize = 64;

/// The answer of the full path's sections (ORG1, LA3 K22): their wakes, their removed-handle notes and the references they could not give back,
/// collected in one answer and the emptied spares `take_notify` hands out in turn (so that a section that starts while another's answer is still being acted
/// on has room). One per holder of the full path's state, owned by the user state (or by a test's world), never by the registry: a converted call (ORG4) brings its own
/// answer instead. At most `SPARES` answers are outstanding.
pub struct Section {
    /// The section's own answer (its `&mut` paths collect here).
    pub(crate) ans: Answer,
    /// The destructions this section's call has begun and not finished (ORG1: the call's own list; ORG4: it lives in the call's section, so no registry holds
    /// one and two calls at once pay two lists). Paid by the call before it returns (`pay_dying`).
    pub(crate) dying: crate::dying::Dying,
    /// KSC6, K25: a creation of this call was refused for want of room that garbage may hold (set where the refusal is made, read by the call's `room_decide`).
    pub(crate) short: bool,
    spares: ChunkVec<Notify>,
    /// The section is a thread's own, made with the thread for its waits (WN2): a wait that can sleep runs on it (WN3).
    own_of_thread: bool,
}

/// The room a thread's own section has for removed-handle notes and for references owed (`Section::new_own`, WN2).
pub const OWN_NOTES: usize = 4;

impl Section {
    /// A section answer with no room made (`ObjsCx::obs_enable` and `obs_admit` make it).
    pub fn new() -> Section {
        Section {
            ans: Answer::registry_own(),
            dying: crate::dying::Dying::new(),
            short: false,
            spares: ChunkVec::new(),
            own_of_thread: false,
        }
    }

    /// A thread's own section (WN2), made in its box (KT13: a section is built on no caller's frame): room for [`OWN_NOTES`] removed-handle notes and
    /// references owed, reserved once; none for thread ids or ports, and it makes none (`own` false, WN3: its answer allocates nothing, so every wake
    /// it collects goes on its chain, [`Answer::drain_wakes`]). Its view may not allocate under a lock ([`View::may_grow`]).
    ///
    /// # Errors
    /// `NoMem` when the heap has no room for the box or the two rooms.
    #[inline(never)]
    pub fn new_own() -> Result<crate::fbox::FBox<Section>, NoMem> {
        let mut s = crate::fbox::FBox::try_new_with(Section::new).map_err(|_| NoMem)?;
        s.own_of_thread = true;
        s.ans.own = false;
        s.ans.room = ReplyRoom::Own;
        s.ans.gone.try_reserve(OWN_NOTES).map_err(|_| NoMem)?;
        s.ans.release.try_reserve(OWN_NOTES).map_err(|_| NoMem)?;
        Ok(s)
    }

    /// Notes of removed handles and references owed that found no room in this section ([`Answer::gone_short`]).
    pub fn gone_short(&self) -> u32 {
        self.ans.gone_short()
    }

    /// Whether the section is a thread's own ([`Section::new_own`]).
    pub fn own_of_thread(&self) -> bool {
        self.own_of_thread
    }

    /// The answer and `want` spares made roomy for `t` threads and `p` ports. A frame of its own (KT13).
    #[inline(never)]
    fn fill_spares(&mut self, want: usize, t: usize, p: usize) -> Result<(), NoMem> {
        fit(&mut self.ans.notify, t, p)?;
        self.fit_gone()?;
        while self.spares.len() < want {
            let mut n = Notify::default();
            fit(&mut n, t, p)?;
            self.spares.try_push(n).reserved();
        }
        Ok(())
    }

    /// The answer and the spares topped up for `t` threads and `p` ports. A frame of its own (KT13).
    #[inline(never)]
    fn refit(&mut self, t: usize, p: usize) -> Result<(), NoMem> {
        fit(&mut self.ans.notify, t, p)?;
        self.fit_gone()?;
        for n in self.spares.iter_mut() {
            fit(n, t, p)?;
        }
        Ok(())
    }

    /// Room for the removed-handle notes of the biggest section there is: a teardown's slice closes [`SECTION_GONE`] handles (K22: the answer of such a
    /// section is fitted for them, before any lock, so no note of a close is lost for want of room).
    fn fit_gone(&mut self) -> Result<(), NoMem> {
        self.ans
            .gone
            .try_reserve(
                SECTION_GONE
                    .saturating_add(3)
                    .saturating_sub(self.ans.gone.len()),
            )
            .map_err(|_| NoMem)
    }

    /// The answer collected so far (the wakes, the removed-handle notes, the references owed).
    pub fn answer(&mut self) -> &mut Answer {
        &mut self.ans
    }

    /// Clear the call's shortage note.
    pub fn clear_short(&mut self) {
        self.short = false;
    }

    /// Read and clear the call's shortage note (K25).
    pub fn take_short(&mut self) -> bool {
        core::mem::take(&mut self.short)
    }

    /// Room for what one converted call (ORG4) can collect, **before any lock**: every wake an admitted thread or live port can make, and the removed-handle
    /// notes of the biggest section. Allocates only to grow; `Err`: no memory (the call takes the legacy path).
    pub fn fit_call<T: Object>(&mut self, shared: &Shared<T>) -> Result<(), NoMem> {
        self.ans.fit(shared)?;
        self.fit_gone()?;
        if !self.own_of_thread {
            self.ans.room = ReplyRoom::Made;
        }
        Ok(())
    }

    /// Room for [`RESERVE_NOTES`] removed-handle notes and the references owed, in one frame or less: what a section that cannot be refused takes
    /// from the reserve when [`fit_call`](Self::fit_call) is refused. A wake with no room goes on a chain; a note with none is lost, so who closes
    /// handles in such a section closes no more than [`note_room`](Self::note_room) of them. Allocates only to grow.
    ///
    /// # Errors
    /// `NoMem` when the heap has no room.
    pub fn fit_notes(&mut self) -> Result<(), NoMem> {
        self.ans
            .gone
            .try_reserve(RESERVE_NOTES.saturating_sub(self.ans.gone.len()))
            .map_err(|_| NoMem)?;
        self.ans
            .release
            .try_reserve(MAX_MSG_HANDLES.saturating_sub(self.ans.release.len()))
            .map_err(|_| NoMem)
    }

    /// The removed-handle notes there is room for now.
    pub fn note_room(&self) -> usize {
        self.ans.gone.capacity().saturating_sub(self.ans.gone.len())
    }

    /// Whether the section gave its room back for a sleep and has not been fitted since (WN6).
    pub fn room_given(&self) -> bool {
        self.ans.room == ReplyRoom::Given
    }

    /// The call is about to sleep: its room for wakes goes back to the heap until it wakes (`Answer::shrink_room`). A thread's own section keeps what
    /// it has (WN3): it is the thread's for its life, and a woken wait makes nothing.
    pub fn idle(&mut self) {
        if !self.own_of_thread {
            self.ans.shrink_room();
            self.ans.room = ReplyRoom::Given;
        }
    }

    /// Empty the section for the next call (its room stays): what a finished call leaves is none of the next call's.
    pub fn clear_call(&mut self) {
        self.ans.clear();
        self.ans.refused = false;
        self.dying = crate::dying::Dying::new();
        self.short = false;
    }

    /// The call's dying list (the destructions it began and has not paid).
    pub fn dying(&self) -> &crate::dying::Dying {
        &self.dying
    }

    /// Take the call's dying list out (what a payer carries across the unlock; an empty one is left).
    pub fn take_dying(&mut self) -> crate::dying::Dying {
        core::mem::take(&mut self.dying)
    }

    /// Put a dying list back (a section's own, over the empty one).
    pub fn put_dying(&mut self, d: crate::dying::Dying) {
        self.dying = d;
    }
}

impl Default for Section {
    fn default() -> Self {
        Section::new()
    }
}

/// Why a registration on a view was not made (`Ok(false)` is "the predicate holds or the object went").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// No memory for a `Call`'s map entry (the registry's own path), or the registry does not observe.
    NoMem,
    /// A `Call`'s map has no room made and a view over a caller's answer does not allocate under a lock: the full path makes it.
    Full,
}

impl From<Refused> for NoMem {
    fn from(_: Refused) -> NoMem {
        NoMem
    }
}

/// What a mutation under [`View::with_pair_settled`] may reach while it holds the slots: the timers (a timer's clock and queues) and the shared words
/// (the IPC meter, moved in the take that queues or takes the bytes, so a reader's take never runs before the writer's add).
pub(crate) struct SettleCx<'a, T: Object> {
    pub timers: &'a crate::timer::TimerSet,
    pub shared: &'a Shared<T>,
    /// The section may allocate under the lock (the registry's own paths, on the full path; a view over a caller's answer may not: K6).
    pub may_grow: bool,
}

/// What a mutation of a channel end made of a call (CALL2), in the take that did it (`Settled::arrived`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Arrival {
    /// A reply was staged in the call `id`'s record on the first slot (the caller's end): the call's waiter is woken in the same take.
    Reply(u64),
    /// The call `id` was made on the **second** slot (the caller's end, the peer of the one the request was queued on): its wait is registered there in the same take
    /// (`Answer::call`).
    Call(u64),
}

/// What [`View::tell_bound`] did: whether its `f` ran and said go on (the binding was told), and whether the object's list took an insert with no room.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Told {
    pub ran: bool,
    pub short: bool,
    /// The binding told carries a byte count (D32): the object's count of such bindings (`Slot::thr`) goes up with its join.
    pub counted: bool,
}

/// What a mutation under [`View::with_pair_settled`] says of itself: its answer, whether it changed the object (a refusal settles nothing), the
/// signals of the object it asserted (WOB3) and the call's event it made (`arrived`).
pub(crate) struct Settled<R> {
    pub out: R,
    pub changed: bool,
    pub asserted: u32,
    pub arrived: Option<Arrival>,
}

/// The observer state a section reaches under the lock of the list in hand: the records, the counts and the caller's answer.
pub(crate) struct Obs<'a> {
    recs: &'a RecArena,
    oc: &'a ObsCounters,
    units: &'a core::sync::atomic::AtomicU64,
    ans: &'a mut Answer,
}

/// A shared-reference view of a registry (OSP4 part 3): the slot cells (each slot under its own lock), the registry's shared part, its timers and a
/// caller's answer. Everything a hot call needs of the observers runs here; nothing needs the registry's owner.
pub struct View<'a, T: Object> {
    shared: &'a Shared<T>,
    timers: &'a crate::timer::TimerSet,
    ans: &'a mut Answer,
}

impl<T: Object> crate::object::Barrier for View<'_, T> {
    fn shade(&mut self, id: ObjId) {
        self.shared.shade(id);
    }
    fn note_transfer(&mut self) {
        self.shared.note_transfer();
    }
    fn handle_gone(&mut self, obj: ObjId, table: u64, handle: u64) {
        View::handle_gone(self, obj, table, handle);
    }
}

impl<'a, T: Object> View<'a, T> {
    /// May the view allocate under an object's lock (the registry's own answer, on the full path)? A caller's view may not (K6): what would need it goes
    /// to the full path.
    pub fn may_grow(&self) -> bool {
        self.ans.own
    }

    /// A view over `shared` (and the registry's `timers`), collecting into `ans` (fitted by the caller before any lock).
    pub fn new(
        shared: &'a Shared<T>,
        timers: &'a crate::timer::TimerSet,
        ans: &'a mut Answer,
    ) -> View<'a, T> {
        View {
            shared,
            timers,
            ans,
        }
    }

    /// The shared part.
    pub fn shared(&self) -> &'a Shared<T> {
        self.shared
    }

    /// The timers.
    pub fn timers(&self) -> &'a crate::timer::TimerSet {
        self.timers
    }

    /// The answer collected so far.
    pub fn answer(&mut self) -> &mut Answer {
        self.ans
    }

    /// The slot cells.
    pub fn cells(&self) -> &'a dyn SlotCells<T> {
        self.shared.cells()
    }

    /// Is the registry observing?
    pub fn observing(&self) -> bool {
        self.shared.obs_counters().on()
    }

    /// Is `id` a live object (its published generation, read with no lock)?
    pub fn is_alive(&self, id: ObjId) -> bool {
        self.cells().published(id.index()) == Some(id.gen())
    }

    /// `f` on live object `id` under its lock (`None`: not live).
    pub fn with_obj<R>(&self, id: ObjId, f: impl FnOnce(&mut T) -> R) -> Option<R> {
        crate::object::with_obj_in(self.cells(), id, f)
    }

    /// `f` on the objects `a` and `b`, both locked, the lower index first (`None` for one that is not live).
    pub fn with_pair<R>(
        &self,
        a: ObjId,
        b: ObjId,
        f: impl FnOnce(Option<&mut T>, Option<&mut T>) -> R,
    ) -> R {
        crate::object::slot_pair(self.cells(), a, b, |x, y| {
            f(
                x.and_then(|s| s.obj.as_mut()),
                y.and_then(|s| s.obj.as_mut()),
            )
        })
    }

    /// `f` on what live object `id`'s second lock keeps (`PORTQ`). `None` when `id` names no live object.
    pub fn with_q<R>(&self, id: ObjId, f: impl FnOnce(&mut T::Q) -> R) -> Option<R> {
        crate::object::with_q_in(self.cells(), id, f)
    }

    /// The observer state of a section, borrowed from the view.
    fn obs(&mut self) -> Obs<'_> {
        Obs {
            recs: &self.shared.recs,
            oc: self.shared.obs_counters(),
            units: self.shared.port_units_cell(),
            ans: self.ans,
        }
    }

    /// `f` on the list of observers of `id` (`q`: a port's, under its second lock, while it is `id`'s: a destroyed port's went with its state), its
    /// stored word and its end's call map. The slot's list by index: a destroyed object's list is emptied this way.
    fn with_list(&mut self, id: ObjId, q: bool, f: &mut ListFn<'_>) {
        let cells = self.cells();
        let mut obs = self.obs();
        if q {
            cells.with_q_of(id, &mut |qq| {
                if let Some((ol, sig)) = T::q_list(qq) {
                    f(&mut obs, ol, sig, None);
                }
            });
        } else {
            cells.with(id.index(), &mut |s| {
                let Slot { ol, sig, obj, .. } = s;
                f(&mut obs, ol, sig, obj.as_mut().and_then(|o| o.call_map()));
            });
        }
    }

    /// Record `rec` (admitted: `Registry::obs_rec_of`) waits for `kind` on `obj`, through `via`, replacing any earlier registration of its own. The
    /// predicate is evaluated again against the stored word (and, for a `Call`, the end's map) **under the lock of the list the record goes on**, in
    /// the take that appends it (PK1 with no lock around the caller's look and the registration: a mutation settles in its own take, so between the
    /// caller's look and this take it either has stored its word, which this sees, or comes after the append, and wakes the record). `Ok(true)`:
    /// registered. `Ok(false)`: not registered, because the predicate already holds or the object is gone; the caller does not sleep but looks again.
    /// `Err`: see [`Refused`]; the record is not registered (an earlier registration of its own is gone).
    pub fn register(
        &mut self,
        rec: u32,
        obj: ObjId,
        kind: ObsKind,
        via: Via,
    ) -> Result<bool, Refused> {
        if !self.observing() {
            return Err(Refused::NoMem);
        }
        if let ObsKind::Poller(_) = kind {
            return self.port_waiter_register(rec, obj, via, || 0);
        }
        if !self.is_alive(obj) {
            return Ok(false);
        }
        self.forget(rec);
        // (unlinked: nothing writes the word of an earlier wait any more; a caller that goes round a wait looks at it after a `forget` and before this)
        self.shared.recs.set_matched(rec, 0);
        // (on the object's list, and a call in its end's map, in one take of its lock; a port's waiters are under its second lock, taken after)
        let cells = self.cells();
        let mut obs = self.obs();
        // (0: gone, 1: registered, 2: a port, 3: the predicate holds already)
        let mut state = 0u8;
        cells.with(obj.index(), &mut |s| {
            state = register_in_slot(&mut obs, s, rec, obj, kind, via);
        });
        if state == 2 {
            state = 0;
            cells.with_q_of(obj, &mut |q| {
                if let Some((ol, sig)) = T::q_list(q) {
                    if met(
                        kind,
                        Shown {
                            word: *sig,
                            fill: 0,
                        },
                        None,
                    ) {
                        state = 3;
                        return;
                    }
                    obs.recs.set_on(rec, Some(On { obj, kind, via }));
                    obs.recs.set_q(rec, true);
                    obs.append_in(ol, rec);
                    state = 1;
                }
            });
        }
        Ok(state == 1)
    }

    /// Record `rec` was woken another way (a timeout, a kill, or it finished): its registration goes. Whether it had one. Takes the lock of the list it
    /// is on (read first with no lock; checked under the lock: a mutation that unlinked it meanwhile leaves nothing to do).
    pub fn forget(&mut self, rec: u32) -> bool {
        let Some(r) = self.shared.recs.get(rec) else {
            return false;
        };
        let port = match r.on {
            Some(on) => matches!(on.kind, ObsKind::Poller(_)),
            None => {
                RecArena::unlisted_fence();
                false
            }
        };
        // (a port's waiter: taken off its bucket under `PORTQ`; a grant nobody used, of this registration or an earlier one, goes back)
        if port || self.shared.recs.bucket(rec) == GRANTED {
            let (listed, granted) = self.port_unfile(rec);
            if granted {
                self.port_grant_return(self.shared.recs.obj(rec));
            }
            return listed;
        }
        let Some(on) = r.on else {
            return false;
        };
        let mut out = None;
        let of = ListOf {
            index: on.obj.index(),
            q: r.q,
        };
        self.with_list(on.obj, r.q, &mut |obs, ol, _, map| {
            out = obs.unregister_in(ol, map, rec, of);
        });
        out.is_some()
    }

    /// Record `rec` is at a port no longer: taken off its bucket if it is filed, or else its grant taken from it. (Listed, granted.) One take of the
    /// port's `PORTQ`, so a rule that grants it meanwhile is seen.
    fn port_unfile(&mut self, rec: u32) -> (bool, bool) {
        let port = self.shared.recs.obj(rec);
        let cells = self.cells();
        let mut obs = self.obs();
        let done = crate::object::with_q_in(cells, port, |q| {
            let Some(PortRule {
                ready,
                limit,
                waiters,
            }) = T::q_port(q)
            else {
                return (false, false);
            };
            let p = obs.recs.bucket(rec);
            if p == GRANTED {
                obs.recs.set_bucket(rec, 0);
                // (the thread runs: it is no longer one of the woken that have not, so a thread that blocks claims no item. The hints follow, for
                // the scheduler's hook; the rule does not run, the caller goes on to take)
                waiters.inflight = waiters.inflight.saturating_sub(1);
                let (work, waiting) =
                    (ready > waiters.inflight as usize, waiters.buckets.mask != 0);
                if limit != 0 {
                    cells.aux(port.index(), &mut |a| a.port.publish(work, waiting));
                }
                return (false, true);
            }
            let of = ListOf {
                index: port.index(),
                q: true,
            };
            let mut listed = false;
            if obs.recs.get(rec).and_then(|r| r.on).is_some() {
                listed = waiters
                    .buckets
                    .with(p, |list| obs.unregister_in(list, None, rec, of).is_some())
                    == Some(true);
            }
            (listed, false)
        });
        // (a port that is gone woke its waiters and took its grants with it)
        done.unwrap_or_else(|| {
            self.shared.recs.set_bucket(rec, 0);
            (false, false)
        })
    }

    /// A grant of `port`'s that its waiter never ran to hold: with a limit, its unit goes back, and the rule runs.
    fn port_grant_return(&mut self, port: ObjId) {
        let limit = self.shared.port_limit(port).unwrap_or(0);
        let cells = self.cells();
        let mut obs = self.obs();
        crate::object::with_q_in(cells, port, |q| {
            if limit != 0 {
                cells.aux(port.index(), &mut |a| a.port.sub(port.gen()));
            }
            port_rule::<T>(cells, &mut obs, q, port);
        });
    }

    // --- a port's waiters and its limit (IPF2) ---

    /// Refile the next waiter on `hart`'s list ([`Shared::port_priority_changed`]) under the priority `priority` reads for its thread. False: the list
    /// is empty. The caller holds no lock.
    pub fn port_refile_next(
        &mut self,
        hooks: &crate::portwait::PortHooks,
        hart: usize,
        priority: impl FnOnce(Tid) -> u8,
    ) -> bool {
        let Some(head) = hooks.refile_head(hart) else {
            return false;
        };
        let Some(rec) = self.shared.recs.refile_pop(head) else {
            return false;
        };
        if let Some(thread) = self.shared.recs.thread(rec) {
            self.port_refile(rec, || priority(thread));
        }
        true
    }

    /// Record `rec` files itself to take from port `port`, through `via`, under the priority `priority` reads (the thread's effective priority),
    /// replacing any earlier registration of its own; then the port's rule runs (in the same take of `PORTQ`), which may wake `rec` itself. The record is
    /// marked registered before the priority is read, with a `SeqCst` fence between: a change of priority either is read here or finds the record
    /// registered and refiles it ([`View::port_refile`]). `Ok(false)`: `port` is no live port.
    pub fn port_waiter_register(
        &mut self,
        rec: u32,
        port: ObjId,
        via: Via,
        priority: impl FnOnce() -> u8,
    ) -> Result<bool, Refused> {
        if !self.observing() {
            return Err(Refused::NoMem);
        }
        self.forget(rec);
        self.shared.recs.set_matched(rec, 0);
        let cells = self.cells();
        let mut obs = self.obs();
        let filed = crate::object::with_q_in(cells, port, |q| {
            let Some(PortRule { waiters, .. }) = T::q_port(q) else {
                return false;
            };
            obs.recs.set_on(
                rec,
                Some(On {
                    obj: port,
                    kind: ObsKind::Poller(abi::signals::READABLE),
                    via,
                }),
            );
            obs.recs.set_q(rec, true);
            if !cfg!(feature = "fault-port-register-no-fence") {
                crate::sync::fence(crate::sync::Ordering::SeqCst);
            }
            let p = u32::from(priority()).min(GRANTED - 1);
            waiters.buckets.push(obs.recs, rec, p);
            obs.oc.registered.fetch_add(1, Relaxed);
            port_rule::<T>(cells, &mut obs, q, port);
            true
        });
        Ok(filed.unwrap_or(false))
    }

    /// Record `rec`'s thread (`assoc`: its own) has stopped waiting at a port: whether the port's rule woke it (it holds a grant, which the caller
    /// must use or give back with [`View::port_finish`]). The thread holds it from here until that: a block gives up the unit reserved for it (with a
    /// limit) and has the port look for another waiter to wake (with or without). A record still filed is taken off. The caller has not blocked since
    /// the wake.
    pub fn port_waiter_leave(&mut self, rec: u32, assoc: &crate::portwait::Assoc) -> bool {
        let filed = self
            .shared
            .recs
            .get(rec)
            .and_then(|r| r.on)
            .is_some_and(|on| matches!(on.kind, ObsKind::Poller(_)));
        if !filed {
            RecArena::unlisted_fence();
            if self.shared.recs.bucket(rec) != GRANTED {
                return false;
            }
        }
        let port = self.shared.recs.obj(rec);
        let granted = self.port_unfile(rec).1;
        if granted && self.shared.port_limit(port).is_some() {
            assoc.hold(port);
        }
        granted
    }

    /// The effective priority of record `rec`'s thread changed: if it is filed at a port, it moves to the head of the new priority's list (it counts as
    /// the most recent of it). `priority` is read under `PORTQ`, after the caller's change is published; a record its owner unfiled meanwhile is not
    /// touched.
    pub fn port_refile(&mut self, rec: u32, priority: impl FnOnce() -> u8) {
        // (the other side of `port_waiter_register`'s fence: the new priority is published before the record is looked at)
        crate::sync::fence(crate::sync::Ordering::SeqCst);
        let Some(on) = self.shared.recs.get(rec).and_then(|r| r.on) else {
            return;
        };
        if !matches!(on.kind, ObsKind::Poller(_)) {
            return;
        }
        let cells = self.cells();
        let obs = self.obs();
        crate::object::with_q_in(cells, on.obj, |q| {
            // (under `PORTQ`: the owner unfiles under it, so a record still filed here stays so for the take)
            let still = obs
                .recs
                .get(rec)
                .and_then(|r| r.on)
                .is_some_and(|now| now.obj == on.obj && matches!(now.kind, ObsKind::Poller(_)));
            if !still && !cfg!(feature = "fault-port-refile-unchecked") {
                return;
            }
            let Some(PortRule { waiters, .. }) = T::q_port(q) else {
                return;
            };
            let p = u32::from(priority()).min(GRANTED - 1);
            let old = obs.recs.bucket(rec);
            if p == old {
                return;
            }
            let Some(r) = obs.recs.get(rec) else {
                return;
            };
            if old >= GRANTED {
                return;
            }
            waiters.buckets.remove(obs.recs, old, r.prev, r.next);
            waiters.buckets.push(obs.recs, rec, p);
        });
    }

    /// May the caller take from `port` now? With a limit, a unit of the port's count is reserved for it (a `granted` caller has one already). True
    /// for a port that is gone (the take reports it). No lock.
    pub fn port_admit(
        &mut self,
        port: ObjId,
        granted: bool,
        assoc: &crate::portwait::Assoc,
    ) -> bool {
        if granted {
            return true;
        }
        match self.shared.port_limit(port) {
            None | Some(0) => true,
            Some(_) => {
                let mut ok = false;
                self.cells()
                    .aux(port.index(), &mut |a| ok = a.port.reserve(port.gen()));
                if ok {
                    assoc.hold(port);
                }
                ok
            }
        }
    }

    /// The caller's take from `port` is over (`took`: it got an item; `granted`: it was woken by the port's rule; `admitted`: [`View::port_admit`]'s
    /// answer). A grant is used up; with a limit, a take that got something makes the caller associated with the port (leaving any other), one that
    /// got nothing gives the unit back; then the port's rule runs. Also how a woken waiter that will not take gives its grant back
    /// (`granted`, `admitted`, not `took`).
    pub fn port_finish(
        &mut self,
        port: ObjId,
        assoc: &crate::portwait::Assoc,
        granted: bool,
        admitted: bool,
        took: bool,
    ) {
        // (what was held for this take: a unit is the association's now, or goes back below; a claim on a port with no limit ends)
        let _ = assoc.release();
        let limit = self.shared.port_limit(port).unwrap_or(0);
        if !granted && limit == 0 {
            return;
        }
        let cells = self.cells();
        let mut old = None;
        if limit != 0 && admitted && took {
            match assoc.take() {
                Some((q, true)) if q != port => old = Some(q),
                Some((q, true)) => {
                    cells.aux(q.index(), &mut |a| a.port.sub(q.gen()));
                }
                _ => {}
            }
            assoc.join(port);
        }
        let mut obs = self.obs();
        crate::object::with_q_in(cells, port, |q| {
            if limit != 0 && admitted && !took {
                cells.aux(port.index(), &mut |a| a.port.sub(port.gen()));
            }
            port_rule::<T>(cells, &mut obs, q, port);
        });
        if let Some(q) = old {
            self.port_unit_back(q);
        }
    }

    /// The caller's association ends because it waits on that port again ("until its next wait on that port"): its unit goes back, and **no rule
    /// runs here**. The caller asks to take next ([`View::port_admit`]) and ends with [`View::port_finish`], which runs the rule: a returning
    /// worker takes the next item itself, not a sleeper woken in its place (no lock).
    pub fn port_leave(&mut self, assoc: &crate::portwait::Assoc) {
        if let Some((port, true)) = assoc.take() {
            let cells = self.cells();
            cells.aux(port.index(), &mut |a| a.port.sub(port.gen()));
        }
    }

    /// One unit of `port`'s count back, and its rule, under its `PORTQ` (nothing for a port that is gone).
    fn port_unit_back(&mut self, port: ObjId) {
        let cells = self.cells();
        let mut obs = self.obs();
        crate::object::with_q_in(cells, port, |q| {
            cells.aux(port.index(), &mut |a| a.port.sub(port.gen()));
            port_rule::<T>(cells, &mut obs, q, port);
        });
    }

    /// The rule of the port in slot `index`, which the scheduler's hook marked ([`crate::portwait::PortHooks`]): a port destroyed since (and whatever
    /// is in the slot now) is looked at as it is now.
    pub fn port_drain(&mut self, index: u32) {
        let cells = self.cells();
        let Some(gen) = cells.published(index) else {
            return;
        };
        let port = ObjId::from_parts(index, gen);
        let mut obs = self.obs();
        crate::object::with_q_in(cells, port, |q| {
            port_rule::<T>(cells, &mut obs, q, port);
        });
    }

    /// Is record `rec` still registered (on an object's list)? Read under the lock of the list it is on, so a mutation that woke it (and unlinked it
    /// under that lock) before this look is seen: what a hot wait asks after it prepared to block and before it sleeps (PK1, OSP4 part 3), since a wake
    /// that came before the preparation is not remembered.
    pub fn still_registered(&self, rec: u32) -> bool {
        let Some(r) = self.shared.recs.get(rec) else {
            return false;
        };
        let Some(on) = r.on else {
            RecArena::unlisted_fence();
            return false;
        };
        let recs = &self.shared.recs;
        let mut still = false;
        if r.q {
            self.cells().with_q_of(on.obj, &mut |_| {
                still = recs.get(rec).is_some_and(|x| x.on.is_some());
            });
        } else {
            self.cells().with(on.obj.index(), &mut |_| {
                still = recs.get(rec).is_some_and(|x| x.on.is_some());
            });
        }
        still
    }

    /// Is record `rec` still registered? **No lock** (IPF1: a `channel_call`'s sleep, whose wake is this: the record unlinked by the reply, the peer's
    /// end or the handle's). The unlink's store of `on` is `Release` and a look that reads it unlinked fences `Acquire` ([`RecArena::unlisted_fence`]);
    /// one that still reads it linked is right to sleep, because the waiter prepared to block before this look (PK1) and whoever unlinks the record
    /// wakes its thread after, which finds it prepared.
    pub fn listed_now(&self, rec: u32) -> bool {
        let listed = self.shared.recs.get(rec).is_some_and(|r| r.on.is_some());
        if !listed {
            RecArena::unlisted_fence();
        }
        listed
    }

    /// The stored signal word of live object `id` (a port's is with its ready list), read under its lock (`None`: not live). What a hot wait's predicate
    /// looks at, the word its registration is checked against (PK1).
    pub fn stored_signals(&self, id: ObjId) -> Option<u32> {
        stored_signals_in(self.cells(), id)
    }

    /// The word `id`'s state derives (`None`: not live), its locks (and its peer's) taken for the look: what the full path's `object_wait` decides and
    /// reports by (OSP4 part 3, review n7: the stored word may lag it between a full-path mutation and its settle, two full-path takes, which a hot call
    /// does not hold; a wait registered in that gap is woken by the settle, PK1).
    pub fn derived_signals(&self, id: ObjId) -> Option<u32> {
        derived_word_in(self.cells(), id)
    }

    /// The word and the fill `id` shows now, derived in one take of its locks (D32).
    pub fn derived_shown(&self, id: ObjId) -> Option<Shown> {
        derived_shown_in(self.cells(), id)
    }

    /// [`View::derived_signals`] as a waiter that asks for `min` bytes sees it (D32; 0: as it is): the word and the fill derived in one take, READABLE decided by the count.
    pub fn derived_signals_min(&self, id: ObjId, min: u64) -> Option<u32> {
        derived_shown_in(self.cells(), id).map(|s| s.for_min(min))
    }

    // --- the mutation side ---

    /// `id`'s mutation is complete: its stored word, and its peer's (whose word follows it), are brought up to date and their observers notified. A
    /// no-op when not observing.
    pub fn settle(&mut self, id: ObjId) {
        self.settle_asserting(id, 0);
    }

    /// `settle`, for a mutation that **asserts** the signals `bits` of `id` (WOB3, W-SPEC amendment of 2026-12-04 item 3): it writes them to 1, whether or
    /// not they were 1. The EDGE bindings of `id` that watch them are listed even when the bits did not rise; a rise alone is an assertion too.
    pub fn settle_asserting(&mut self, id: ObjId, bits: u32) {
        if !self.observing() {
            return;
        }
        let Some((peer, port)) = self.with_obj(id, |o| (o.peer(), o.is_port())) else {
            return;
        };
        if port {
            self.settle_q(id);
            return;
        }
        self.settle_with_peer(id, peer, bits);
    }

    /// `settle_asserting` of `id`, whose peer (if it has one) the caller knows: the two words worked out, stored, their lists evaluated and their
    /// bindings told in **one take** of the pair's locks.
    pub fn settle_with_peer(&mut self, id: ObjId, peer: Option<ObjId>, bits: u32) {
        let _ = self.with_pair_settled(id, peer, |_, _, _| Settled {
            out: (),
            changed: true,
            asserted: bits,
            arrived: None,
        });
    }

    /// `f` on the slots of `id` and its peer `peer` (which the caller knows; `None` for an object with none, or a peer gone), then **in the same take**
    /// of the pair's locks (ascending) the two words are stored, the lists evaluated, the calls waiting for the reply `f` says it queued on `id` woken,
    /// and the bindings of either told (the lower object's first; each port under its `PORTQ`, taken under the object's lock): a mutation and its
    /// settle are one take (OSP4 review finding 4), so a waiter registering between them cannot be lost, and no later mutation's cascade can overtake
    /// this one's. `None` when `id` is not live (and `f` did not run). `f` says whether it changed anything ([`Settled::changed`]): a refusal settles
    /// nothing. `f` is given what of the registry it may read in the take ([`SettleCx`]).
    pub(crate) fn with_pair_settled<R>(
        &mut self,
        id: ObjId,
        peer: Option<ObjId>,
        f: impl FnOnce(&SettleCx<'_, T>, &mut Slot<T>, Option<&mut Slot<T>>) -> Settled<R>,
    ) -> Option<R> {
        let peer = peer.filter(|&p| p != id);
        let other = peer.unwrap_or(id);
        let shared = self.shared;
        let cx = SettleCx {
            timers: self.timers,
            shared,
            may_grow: self.ans.own,
        };
        let cells = shared.cells();
        let mut obs = self.obs();
        crate::object::slot_pair(cells, id, other, |a, b| {
            let b = if peer.is_some() { b } else { None };
            let a = a?;
            Some(pair_settle_in(cells, &mut obs, &cx, (id, peer), a, b, f))
        })
    }

    /// The binding in `slot` of `port`, which names `obj`, is told `obj`'s signals **in one take** of `obj`'s lock (and its peer's, for the word), the
    /// port's `PORTQ` taken under it as a cascade takes it: `f` runs on the port's state first (it says whether to go on: `port_rearm` arms the
    /// binding there, after checking that the slot still holds it), the binding is noted with the word, and the port's word is stored and its waiters
    /// notified in that take. With `join` (`port_bind`: the binding was made in the port, not yet told anything), it also joins `obj`'s list of
    /// bindings (the room made by `Registry::bound_reserve`), only if the port is still live in that take (a port destroyed meanwhile, on the hot
    /// path, is named by no object's list). A mutation of `obj` settles under the same lock: one before this take shows in the word told, one after it
    /// finds the binding in the list and tells it. (A look at the word and the tell, or the join, in separate takes lost a hot `channel_write` that
    /// came between them on another hart: the binding stayed not ready with a message queued, or a rearm unlisted a binding the write had just listed,
    /// and the port never woke. Red epic gate 47913109180.) With `assert`, the bits set now are asserted: a new EDGE binding reports them once. A dead
    /// `obj` is told `None`. `then` runs after the tell, in the same take, when `f` said go on (a poll's put-back moves the binding to the front there).
    /// Whether `f` ran and said go on, and whether the list's room was short (a bug: `bound_reserve` was not called).
    pub fn tell_bound(
        &mut self,
        (obj, port, slot): (ObjId, ObjId, u32),
        join: bool,
        assert: bool,
        (f, then): (impl FnOnce(&mut T::Q) -> bool, impl FnOnce(&mut T::Q)),
    ) -> Told {
        let enabled = self.observing();
        let cells = self.cells();
        if cells.published(port.index()) != Some(port.gen()) {
            return Told::default();
        }
        let peer = self.with_obj(obj, |o| o.peer()).flatten();
        let other = peer.filter(|&p| p != obj);
        let mut obs = self.obs();
        let mut told = Told::default();
        let mut f = Some(f);
        let mut then = Some(then);
        crate::object::slot_pair(cells, obj, other.unwrap_or(obj), |a, b| {
            let b = if other.is_some() { b } else { None };
            let word = a.as_ref().and_then(|a| {
                a.obj
                    .as_ref()
                    .map(|o| shown_of(o, b.as_ref().and_then(|s| s.obj.as_ref())))
            });
            // (the negative control `fault-bind-told-apart`: `port_bind` told the binding a word it looked at in a take of its own, before this one)
            let tell = !(join && cfg!(feature = "fault-bind-told-apart"));
            let mut live = false;
            cells.with_q_of(port, &mut |q| {
                live = true;
                let Some(f) = f.take() else { return };
                if !f(q) {
                    return;
                }
                told.ran = true;
                told.counted = T::q_binding_counted(q, slot);
                if tell {
                    // (one unit of port work for the one binding told, as a cascade counts one per binding it tells (OF3, `cascade_in`); the units count
                    // work done, and this tell is work no cascade did: a later cascade counts its own)
                    obs.port_units(1);
                    T::q_binding_signals(
                        q,
                        slot,
                        word,
                        match (assert, word) {
                            (true, Some(w)) => Asserted::all_up(w),
                            (_, Some(w)) => Asserted {
                                prev_fill: w.fill,
                                prev_word: w.word,
                                ..Asserted::NONE
                            },
                            _ => Asserted::NONE,
                        },
                    );
                }
                if let Some(then) = then.take() {
                    then(q);
                }
                if enabled {
                    settle_q_in::<T>(cells, &mut obs, q, port);
                }
            });
            if join && live && told.ran {
                if let Some(a) = a {
                    // (the binder's reserved unit is used by this insert: P2b. It is inside that reserve: `bound_reserve` made `bind_reserved` units of room in
                    // the list under this same object's lock, one for each binder that has not joined yet, and only a join (this) or `bound_unreserve` spends
                    // one, each after the binder's own reserve; no other insert into `binds` takes room without one. A binder that skipped its reserve is the
                    // bug `told.short` reports, and then the binding is **not** counted: `watchers` rises only with the entry, so the two agree)
                    a.bind_reserved = a.bind_reserved.saturating_sub(1);
                    told.short = match a.binds.as_mut() {
                        Some(m) => m.insert_reserved((port, slot), told.counted).is_err(),
                        None => true,
                    };
                    if !told.short {
                        a.watchers = a.watchers.saturating_add(1);
                        // (D32: a binding with a byte count is told a change of the fill alone: the object's cascade must run for it)
                        if told.counted {
                            a.thr = a.thr.saturating_add(1);
                        }
                    }
                }
            }
        });
        if enabled && told.ran {
            obs.port_changed(port);
        }
        told
    }

    /// The binding in `slot` of `port` names `obj` (with the unit of room [`Shared::bound_reserve`] made for this binder) and is told `obj`'s signals, the bits
    /// set now asserted: one take of `obj`'s lock (and its peer's), its list, its count and the port's `PORTQ` under it ([`View::tell_bound`]: a hot mutation of
    /// `obj` on another hart is never between the look at its word and the list's join). A port destroyed meanwhile is joined to nothing, and the binder's unit of
    /// room is given back (ORG2, P2b).
    ///
    /// `still` is asked in the port's take: the slot must still hold the binding the binder made (the binder made it in a take of the port's and joins in this
    /// one, so an unbind of its key, or a prune, may have ended it between): a binding ended meanwhile joins nothing, and the bind has come before the end.
    pub fn bound_add(
        &mut self,
        obj: ObjId,
        port: ObjId,
        slot: u32,
        still: impl FnOnce(&mut T::Q) -> bool,
    ) {
        let told = self.tell_bound((obj, port, slot), true, true, (still, |_| {}));
        if !told.ran {
            self.shared.bound_unreserve(obj);
        }
        if told.short {
            debug_assert!(false, "a binding was added with no room made");
            self.shared.note_short_bind();
        }
    }

    /// `f` over `obj`'s signal word (`None`: gone) and `port`'s queue, in one take of the object's lock (and its peer's, for the word) with `PORTQ` under
    /// it, as `tell_bound` takes them: a poll's report of a binding of `obj` (the observed bits are the word as it is while the binding is reported, not
    /// as it was in a look before the port's take). `None` when the port is not live. No settle: the caller's `PORTQ` work is a report, which `poll`
    /// settles after. `obj` is not a port (a port is never bound).
    pub fn with_word_q<R>(
        &self,
        obj: ObjId,
        port: ObjId,
        f: impl FnOnce(Option<Shown>, &mut T::Q) -> R,
    ) -> Option<R> {
        let cells = self.cells();
        if cells.published(port.index()) != Some(port.gen()) {
            return None;
        }
        let peer = self.with_obj(obj, |o| o.peer()).flatten();
        let other = peer.filter(|&p| p != obj);
        let mut f = Some(f);
        let mut out = None;
        crate::object::slot_pair(cells, obj, other.unwrap_or(obj), |a, b| {
            let b = if other.is_some() { b } else { None };
            let word = a.as_ref().and_then(|a| {
                a.obj
                    .as_ref()
                    .map(|o| shown_of(o, b.as_ref().and_then(|s| s.obj.as_ref())))
            });
            cells.with_q_of(port, &mut |q| {
                if let Some(f) = f.take() {
                    out = Some(f(word, q));
                }
            });
        });
        out
    }

    /// `settle` of a port whose ready list changed: it is also named in the answer (once), for its waiters to be considered.
    pub fn settle_port(&mut self, port: ObjId) {
        if !self.observing() {
            return;
        }
        self.obs().port_changed(port);
        self.settle_q(port);
    }

    /// Run `f` on what port `port`'s second lock keeps, then store its word and notify its waiters **in the same take** (`PORTQ`). `None` when `port`
    /// names no live object (and `f` did not run). The port is named in the answer.
    pub fn with_port_settled<R>(
        &mut self,
        port: ObjId,
        f: impl FnOnce(&mut T::Q) -> R,
    ) -> Option<R> {
        let cells = self.cells();
        if cells.published(port.index()) != Some(port.gen()) {
            return None;
        }
        let enabled = self.observing();
        let mut obs = self.obs();
        let mut f = Some(f);
        let mut out = None;
        cells.with_q_of(port, &mut |q| {
            let Some(f) = f.take() else { return };
            out = Some(f(q));
            if enabled {
                settle_q_in::<T>(cells, &mut obs, q, port);
            }
        });
        if enabled && out.is_some() {
            obs.port_changed(port);
        }
        out
    }

    /// Store a port's word and notify its waiters, under its second lock (`PORTQ`). A port is bound by nothing, so it tells no binding.
    fn settle_q(&mut self, port: ObjId) {
        let cells = self.cells();
        if cells.published(port.index()) != Some(port.gen()) {
            return;
        }
        let mut obs = self.obs();
        cells.with_q_of(port, &mut |q| settle_q_in::<T>(cells, &mut obs, q, port));
    }

    /// Call `id` on channel end `end` is over: its record is removed in one take of the end's lock, with its waiter's registration if it is still on the end's list
    /// (a call that ends for any reason but a reply it woke for: a deadline, an interrupt, a kill, the peer going, an abandon), and off the end's list of parked calls.
    /// What a reply staged in it was charged, the reply itself (**moved out whole**: its bytes are freed and its handles given back by the caller, after the lock,
    /// not under it) and the end's job; `None` when the call has no record on this end (its end went with it, or it ended already: every path that ends a call
    /// comes here, so ending twice is harmless).
    /// A staged reply's charge is handed to `credit` (the end's job, the cost) **in that take**: with the end locked it lives, so its use of the job holds
    /// the record; after it, another thread's close may free the job with the charge still on it.
    pub fn call_remove(
        &mut self,
        end: ObjId,
        id: u64,
        out: &mut CallEnded,
        credit: &mut dyn FnMut(crate::job::JobId, usize),
    ) -> bool {
        let cells = self.cells();
        let observing = self.observing();
        let mut obs = self.obs();
        let mut found = false;
        cells.with(end.index(), &mut |s| {
            if s.gen != end.gen() {
                return;
            }
            found = remove_call_in(&mut obs, s, (end, id), observing, out);
            if let (true, Some(j)) = (found && out.cost != 0, out.job) {
                credit(j, out.cost);
            }
        });
        found
    }

    /// Is call `id` of end `end` parked (CALL3)?
    pub fn call_is_parked(&self, end: ObjId, id: u64) -> bool {
        self.with_obj(end, |o| {
            o.call_map_ref()
                .and_then(|m| m.get(&id))
                .is_some_and(CallRec::is_parked)
        })
        .unwrap_or(false)
    }

    /// The thread waiting for call `id` of end `end` is not waiting any more (it was woken by an interrupt or a kill, or means to leave the call parked): its
    /// registration goes, in one take of the end's lock, and the record names no waiter. Nothing to do for a call with none registered.
    pub fn call_unwait(&mut self, end: ObjId, id: u64) {
        let cells = self.cells();
        let observing = self.observing();
        let mut obs = self.obs();
        cells.with(end.index(), &mut |s| {
            if s.gen != end.gen() || !observing {
                return;
            }
            let Slot { ol, obj, .. } = s;
            let Some(map) = obj.as_mut().and_then(|o| o.call_map()) else {
                return;
            };
            let Some(rec) = map.get_mut(&id) else {
                return;
            };
            let waiter = core::mem::replace(&mut rec.waiter, NIL);
            if waiter == NIL {
                return;
            }
            let of = ListOf {
                index: end.index(),
                q: false,
            };
            if obs.recs.get(waiter).is_some_and(|r| {
                r.on.is_some_and(|on| on.obj == end && on.kind == ObsKind::Call(id))
            }) {
                obs.unregister_in(ol, None, waiter, of);
            }
        });
    }

    /// A handle to `obj` was removed: the observers registered through it are removed and woken (they return BAD_HANDLE); those registered through
    /// other handles to the object are untouched. Returns the object's count of port bindings (`Slot::watchers`; 0 when `obj` is not live), read in
    /// the same take: a close looks at the object once (one take of its lock for anything but a port, whose list is under its second lock), not once
    /// for its kind, once for its list and once for its bindings (`handle_dup_close`, OD322).
    pub fn obs_through(&mut self, obj: ObjId, table: u64, handle: u64) -> u32 {
        let observing = self.observing();
        let (index, gen) = (obj.index(), obj.gen());
        let cells = self.cells();
        let mut obs = self.obs();
        let mut found: Option<(bool, u32)> = None;
        cells.with(index, &mut |s| {
            if s.gen != gen {
                return;
            }
            let Slot {
                obj: o,
                watchers,
                ol,
                ..
            } = s;
            let Some(o) = o.as_mut() else {
                return;
            };
            let port = o.is_port();
            // (a channel end with parked calls: the full path abandons those made through the handle, `ipc::end_bindings_made_through`, so the removal is noted)
            let parked = o.call_map().map_or(0, |m| m.parked());
            found = Some((port, watchers.saturating_add(parked as u32)));
            if observing && !port {
                wake_through(
                    &mut obs,
                    ol,
                    o.call_map(),
                    ListOf { index, q: false },
                    (gen, table, handle),
                );
            }
        });
        let Some((port, watchers)) = found else {
            return 0;
        };
        if observing && port {
            // (a port's waiters are under its second lock, `PORTQ`)
            let mut obs = self.obs();
            crate::object::with_q_in(cells, obj, |q| {
                let of = ListOf { index, q: true };
                if let Some((ol, _)) = T::q_list(q) {
                    wake_through(&mut obs, ol, None, of, (gen, table, handle));
                }
                if let Some(PortRule { waiters, .. }) = T::q_port(q) {
                    waiters
                        .buckets
                        .each(|l| wake_through(&mut obs, l, None, of, (gen, table, handle)));
                }
            });
        }
        watchers
    }

    /// A handle to `obj` (`table`'s identity, the value `handle` it had) was removed from its table: the observers registered through it are woken
    /// (`obs_through`), and, **when the object has any binding** (its count read under its lock), the removal is noted in the answer for the full path
    /// to end the bindings made through it (`ipc::end_bindings_made_through`). A plain transfer leaves nothing. Allocates nothing on a caller's answer
    /// (its room for `MAX_MSG_HANDLES` notes is prepaid; a note that finds none is counted, `Answer::gone_short`).
    pub fn handle_gone(&mut self, obj: ObjId, table: u64, handle: u64) {
        if self.obs_through(obj, table, handle) == 0 {
            return;
        }
        let g = &mut self.ans.gone;
        if g.len() < g.capacity() || (self.ans.own && g.try_reserve(1).is_ok()) {
            g.try_push((obj, table, handle)).reserved();
        } else {
            debug_assert!(false, "a removed handle's note found no room");
            self.ans.gone_short = self.ans.gone_short.saturating_add(1);
        }
    }

    /// The object `id` was destroyed (its slot emptied, its generation moved on): every observer of it is removed and woken, its bindings are told it
    /// is gone, and a port's waiters (in `q`, taken out with it) are woken.
    pub(crate) fn destroyed(&mut self, id: ObjId, q: Option<&mut T::Q>) {
        if !self.observing() {
            return;
        }
        let index = id.index();
        let cells = self.cells();
        let mut obs = self.obs();
        // (the slot's list and its bindings in one take of its lock; the bindings' ports under their `PORTQ`, taken under it)
        cells.with(index, &mut |s| {
            let Slot {
                ol,
                sig,
                fill,
                binds,
                gen,
                obj,
                ..
            } = s;
            drain_list(&mut obs, ol, sig, ListOf { index, q: false });
            *fill = 0;
            // (a slot used again since holds another object's list: only the slot of `id`, emptied, is ours)
            if obj.is_none() && *gen == id.gen().saturating_add(1) {
                // (IPF2: a dead port has no ready work and no waiter: a thread still associated with it marks nothing)
                cells.aux(index, &mut |a| a.port.publish(false, false));
                cascade_in(cells, &mut obs, binds.as_deref(), None, Asserted::NONE);
            }
        });
        // (a port's waiters were with its ready list, taken out with it)
        if let Some(q) = q {
            let of = ListOf { index, q: true };
            if let Some((ol, sig)) = T::q_list(q) {
                drain_list(&mut obs, ol, sig, of);
            }
            if let Some(PortRule { waiters, .. }) = T::q_port(q) {
                waiters
                    .buckets
                    .each(|l| drain_list(&mut obs, l, &mut 0, of));
            }
        }
        // (a port that is gone has no waiters to consider: it leaves the answer, whose room is for the live ports)
        self.ans.notify.ports.retain(|p| *p != id);
    }
}

/// `View::register`'s take of the object's lock: the predicate looked at and the record appended (and a call chained in the end's map) in one take.
/// The state (see `register`).
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn register_in_slot<T: Object>(
    obs: &mut Obs<'_>,
    s: &mut Slot<T>,
    rec: u32,
    obj: ObjId,
    kind: ObsKind,
    via: Via,
) -> u8 {
    if s.gen != obj.gen() || s.obj.is_none() {
        return 0;
    }
    if s.obj.as_ref().is_some_and(|o| o.is_port()) {
        return 2;
    }
    let Slot {
        ol,
        obj: o,
        sig,
        fill,
        ..
    } = s;
    let map = o.as_mut().and_then(|o| o.call_map());
    let shown = Shown {
        word: *sig,
        fill: *fill,
    };
    if met(kind, shown, map.as_deref()) {
        return 3;
    }
    obs.recs.set_on(rec, Some(On { obj, kind, via }));
    obs.recs.set_q(rec, false);
    obs.append_in(ol, rec);
    if let (ObsKind::Call(id), Some(map)) = (kind, map) {
        // (the call's record names its waiter: one record, one waiter. A call with no record on this end is over: `met` said so)
        if let Some(c) = map.get_mut(&id) {
            c.waiter = rec;
        }
    }
    1
}

/// `with_pair_settled`'s work inside the take (a frame of its own: KT13): `f`, then the words stored, the lists evaluated and the bindings told.
#[inline(never)]
fn pair_settle_in<T: Object, R>(
    cells: &dyn SlotCells<T>,
    obs: &mut Obs<'_>,
    cx: &SettleCx<'_, T>,
    (id, peer): (ObjId, Option<ObjId>),
    a: &mut Slot<T>,
    mut b: Option<&mut Slot<T>>,
    f: impl FnOnce(&SettleCx<'_, T>, &mut Slot<T>, Option<&mut Slot<T>>) -> Settled<R>,
) -> R {
    let st = f(cx, a, b.as_deref_mut());
    let call = obs.ans.call.take();
    if let Some(Arrival::Call(id)) = st.arrived {
        obs.ans.call_id = id;
    }
    if obs.oc.on() && st.changed {
        settled_in(
            cells,
            obs,
            (id, peer),
            a,
            b,
            (st.asserted, st.arrived, call),
        );
    }
    st.out
}

/// `pair_settle_in` after its mutation changed something: the reply's calls woken, the words stored, the lists evaluated, the bindings told and a
/// call's registration made (a frame of its own: KT13).
#[inline(never)]
#[allow(clippy::type_complexity)]
fn settled_in<T: Object>(
    cells: &dyn SlotCells<T>,
    obs: &mut Obs<'_>,
    (id, peer): (ObjId, Option<ObjId>),
    a: &mut Slot<T>,
    mut b: Option<&mut Slot<T>>,
    (asserted, arrived, call): (u32, Option<Arrival>, Option<CallStart>),
) {
    if let Some(Arrival::Reply(call)) = arrived {
        obs.call_wake_in(a, id, call);
    }
    settle_words_in(cells, obs, (id, peer), a, b.as_deref_mut(), asserted);
    // (a call's wait for the reply, on its own end (the peer of the end its request went to), in the take that queued the request: the reply cannot
    // come before it)
    if let (Some(Arrival::Call(call)), Some(c), Some(p), Some(bs)) = (arrived, call, peer, b) {
        register_call_in(obs, bs, p, (c.rec, call, c.via));
    }
}

/// The two words of a settled pair stored and their lists and bindings told, the lower object's first (a frame of its own: KT13).
#[inline(never)]
fn settle_words_in<T: Object>(
    cells: &dyn SlotCells<T>,
    obs: &mut Obs<'_>,
    (id, peer): (ObjId, Option<ObjId>),
    a: &mut Slot<T>,
    mut b: Option<&mut Slot<T>>,
    asserted: u32,
) {
    let (wa, wb) = {
        let oa = a.obj.as_ref();
        let ob = b.as_ref().and_then(|s| s.obj.as_ref());
        (oa.map(|o| shown_of(o, ob)), ob.map(|o| shown_of(o, oa)))
    };
    // (the lower object's list and bindings first, as two settles in order did)
    let lower_first = peer.is_none_or(|p| id < p);
    if lower_first {
        settle_slot_in(cells, obs, Some(a), wa, id, asserted);
        if let Some(p) = peer {
            settle_slot_in(cells, obs, b.as_deref_mut(), wb, p, 0);
        }
    } else {
        if let Some(p) = peer {
            settle_slot_in(cells, obs, b, wb, p, 0);
        }
        settle_slot_in(cells, obs, Some(a), wa, id, asserted);
    }
}

/// A `channel_call`'s wait for its reply registered on its own end `end` (its lock held; the room in the map was made by the mutation). A frame of its
/// own (KT13).
#[inline(never)]
fn register_call_in<T: Object>(
    obs: &mut Obs<'_>,
    s: &mut Slot<T>,
    end: ObjId,
    (rec, id, via): (Option<u32>, u64, Via),
) {
    let Some(rec) = rec else { return };
    obs.ans.call_registered = register_in_slot(obs, s, rec, end, ObsKind::Call(id), via) == 1;
}

/// One object of a settle, its lock held: its word `w` stored, its list evaluated and, if any port binds it, its bindings told under their ports'
/// `PORTQ` (with what the mutation asserted: `bits`, and every bit that rose). A frame of its own (KT13).
#[inline(never)]
fn settle_slot_in<T: Object>(
    cells: &dyn SlotCells<T>,
    obs: &mut Obs<'_>,
    s: Option<&mut Slot<T>>,
    shown: Option<Shown>,
    oid: ObjId,
    bits: u32,
) {
    let (Some(s), Some(shown)) = (s, shown) else {
        return;
    };
    let w = shown.word;
    let rose = w & !s.sig;
    let prev_fill = s.fill;
    let prev_word = s.sig;
    // (IPF1: a binding is told when its object's word changed or a bit was asserted again, and not else: it has this word already, told under this
    // object's lock (the stored word is what the state derives whenever that lock is free, which `obs_audit` checks, so a bind or a rearm that told the
    // derived word told this one), so the take of a `channel_call`'s reply, which changes nothing of the server's end, takes no `PORTQ` for it)
    // (D32: a binding with a byte count crosses its threshold with no bit changing: while the object has any, a change of the fill alone is news)
    let news = w != s.sig || bits & w != 0 || (s.thr > 0 && shown.fill != s.fill);
    s.sig = w;
    s.fill = shown.fill;
    let Slot {
        ol,
        obj,
        watchers,
        binds,
        ..
    } = s;
    obs.eval_in(
        ol,
        obj.as_mut().and_then(|o| o.call_map()),
        oid,
        false,
        shown,
    );
    if *watchers > 0 && news {
        cascade_in(
            cells,
            obs,
            binds.as_deref(),
            Some(shown),
            Asserted {
                bits: (bits & w) | rose,
                raw: bits,
                prev_fill,
                prev_word,
            },
        );
    }
}

/// A port's word stored and its waiters notified, its `PORTQ` held.
fn settle_q_in<T: Object>(cells: &dyn SlotCells<T>, obs: &mut Obs<'_>, q: &mut T::Q, port: ObjId) {
    let Some(word) = T::q_word(q) else {
        return;
    };
    if let Some((ol, sig)) = T::q_list(q) {
        *sig = word;
        obs.eval_in(ol, None, port, true, Shown { word, fill: 0 });
    }
    port_rule::<T>(cells, obs, q, port);
}

/// The bindings `binds` of an object (its lock held) are told its signals (`None`: it is gone): each port's bindings of it, its list and its waiters in
/// one take of the port's `PORTQ`, taken **under the object's lock** (OSP4 part 3: no scratch copy, and no later mutation's cascade can overtake this
/// one's); each port whose ready list changed is named in the answer. One unit of port work per binding (OF3). Allocates nothing.
fn cascade_in<T: Object>(
    cells: &dyn SlotCells<T>,
    obs: &mut Obs<'_>,
    binds: Option<&crate::fmap::FMap<(ObjId, u32), bool>>,
    signals: Option<Shown>,
    asserted: Asserted,
) {
    use core::ops::Bound::{Excluded, Included, Unbounded};
    let Some(b) = binds else { return };
    let mut next = b.first_key_value().map(|(k, _)| k.0);
    while let Some(port) = next {
        let group = (Included((port, 0u32)), Included((port, u32::MAX)));
        let n = b.range(group).count();
        obs.port_units(n);
        if port_told(cells, obs, port, b, group, signals, asserted) {
            obs.port_changed(port);
        }
        next = b
            .range((Excluded((port, u32::MAX)), Unbounded))
            .next()
            .map(|(k, _)| k.0);
    }
}

type Group = (
    core::ops::Bound<(ObjId, u32)>,
    core::ops::Bound<(ObjId, u32)>,
);

/// The bindings in `group` of `binds` (all of `port`) are told the signals of the object they name; the port's word is stored and its waiters notified,
/// in one take of its `PORTQ`. Whether its ready list changed.
fn port_told<T: Object>(
    cells: &dyn SlotCells<T>,
    obs: &mut Obs<'_>,
    port: ObjId,
    binds: &crate::fmap::FMap<(ObjId, u32), bool>,
    group: Group,
    signals: Option<Shown>,
    asserted: Asserted,
) -> bool {
    if cells.published(port.index()) != Some(port.gen()) {
        return false;
    }
    let mut changed = false;
    cells.with_q_of(port, &mut |q| {
        for (&(_, slot), _) in binds.range(group) {
            changed |= T::q_binding_signals(q, slot, signals, asserted);
        }
        // (the negative control `fault-port-no-binder-wake`: a bound object's change does not settle the ports that bind it, so their waiters are never woken by it)
        if cfg!(feature = "fault-port-no-binder-wake") {
            return;
        }
        settle_q_in::<T>(cells, obs, q, port);
    });
    changed
}

/// Every record of a list unlinked and its thread collected (a destroyed object's), the stored word cleared.
fn drain_list(obs: &mut Obs<'_>, ol: &mut ObsList, sig: &mut u32, of: ListOf) {
    while ol.head != NIL {
        let head = ol.head;
        let thread = obs.recs.thread(head);
        if obs.unregister_in(ol, None, head, of).is_none() {
            break;
        }
        if let Some(t) = thread {
            obs.collect(head, t);
        }
    }
    *sig = 0;
}

impl<T: Object> Registry<T> {
    /// Is the registry observing?
    pub fn observing(&self) -> bool {
        self.shared.obs_counters().on()
    }

    /// The word `id`'s object shows now, worked out from its own state and its peer's (`Object::signal_word`): what the stored word is kept equal to.
    pub fn derived_word(&self, id: ObjId) -> Option<u32> {
        derived_word_in(&*self.cells, id)
    }

    /// The word and the fill `id` shows now (D32).
    pub fn derived_shown(&self, id: ObjId) -> Option<Shown> {
        derived_shown_in(&*self.cells, id)
    }

    /// The stored signal word of `id` (None if it is gone). Meaningful once the registry observes.
    pub fn stored_signals(&self, id: ObjId) -> Option<u32> {
        stored_signals_in(&*self.cells, id)
    }

    /// Store `word` as `id`'s stored word (in its slot, or with a port's ready list).
    fn store_word(&self, id: ObjId, shown: Shown) {
        let word = shown.word;
        if self.with_obj(id, |o| o.is_port()) == Some(true) {
            self.with_q(id, |q| {
                if let Some((_, sig)) = T::q_list(q) {
                    *sig = word;
                }
            });
        } else {
            self.with_slot(id, |s| {
                s.sig = word;
                s.fill = shown.fill;
            });
        }
    }

    /// The record of an admitted thread, found by a **scan** of the table: for the host tests, whose worlds have no scheduler record to keep it in
    /// (ORG2, K22: the kernel keeps the record index in the thread's own record, `thread::obs_rec`, and passes it; admission has no map). O(capacity).
    #[cfg(feature = "std-cells")]
    pub fn obs_rec_of(&self, thread: Tid) -> Option<u32> {
        (0..self.shared.recs.capacity() as u32)
            .find(|&i| self.shared.recs.thread(i) == Some(thread) && thread != u64::MAX)
    }

    /// Where the thread of record `rec` waits, if it does: the object, what for and through which handle.
    pub fn obs_registration_of(&self, rec: u32) -> Option<(ObjId, ObsKind, Via)> {
        self.shared
            .recs
            .get(rec)
            .and_then(|r| r.on)
            .map(|on| (on.obj, on.kind, on.via))
    }

    /// [`Registry::obs_registration_of`] for a thread, found by a scan (the host tests').
    #[cfg(feature = "std-cells")]
    pub fn obs_registration(&self, thread: Tid) -> Option<(ObjId, ObsKind, Via)> {
        self.obs_registration_of(self.obs_rec_of(thread)?)
    }

    /// How many threads are registered.
    pub fn obs_len(&self) -> usize {
        self.shared.obs_counters().registered()
    }

    /// Does a `Call` wait for call `id` on `end` (its record is there and names a waiter)?
    pub fn obs_call_waits(&self, end: ObjId, id: u64) -> bool {
        self.with_obj(end, |o| {
            o.call_map_ref()
                .and_then(|m| m.get(&id))
                .is_some_and(|e| e.waiter != NIL)
        })
        .unwrap_or(false)
    }

    /// Wakes that found no room in the answer (zero in a correct kernel).
    pub fn obs_lost(&self) -> u32 {
        self.shared.obs_counters().lost.load(Relaxed)
    }

    // --- the mutation side (wrappers over the view) ---

    /// Is a reply staged in call `id`'s record on `end`, with no read of it holding it (so a call that registers now must not wait)?
    pub fn obs_call_replied(&self, end: ObjId, id: u64) -> bool {
        self.with_obj(end, |o| {
            o.call_map_ref()
                .and_then(|m| m.get(&id))
                .is_some_and(CallRec::replied)
        })
        .unwrap_or(false)
    }

    /// Every thread that waits now: (thread, object, what for, through which handle), for the stall report and the audits.
    pub fn obs_registrations(&self) -> alloc::vec::Vec<(Tid, ObjId, ObsKind, Via)> {
        self.used_recs()
            .filter_map(|(_, r)| r.on.map(|on| (r.thread, on.obj, on.kind, on.via)))
            .collect()
    }

    /// How many threads wait on object `obj` now (registered in its observer list, so committed to sleep: the predicate was judged false in the registering take): for a
    /// test that must know a thread is asleep on this object, not only that some thread slept (`debug_stat` 441).
    pub fn obs_waiting_on(&self, obj: ObjId) -> usize {
        self.used_recs()
            .filter(|(_, r)| r.on.is_some_and(|on| on.obj == obj))
            .count()
    }

    /// The `wait-audit` check (W-SPEC amendment of 2026-12-04, item 5; WOB2): after a section, no observer that is still registered has a true predicate. A `Mask`
    /// observer's mask meets no bit of its object's stored word, and a `Call` has neither its peer gone nor its reply queued. (A `Poller` may: the port wakes one
    /// at a time and the poll passes the baton on, L21b.) An observer on a dead object is also a defect: its destruction wakes them all.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (the `wait-audit` debug feature and the tests: the report is formatted text)
    pub fn obs_audit_waiting(&self) -> Result<(), alloc::string::String> {
        for (_, r) in self.used_recs() {
            let Some(on) = r.on else { continue };
            let Some(sig) = self.stored_signals(on.obj) else {
                return Err(alloc::format!("thread {} waits on a dead object", r.thread));
            };
            let fill = self.with_slot(on.obj, |s| s.fill).unwrap_or_default();
            match on.kind {
                ObsKind::Count(m, n) if (Shown { word: sig, fill }).for_min(n) & m != 0 => {
                    return Err(alloc::format!(
                        "thread {} waits for {m:#x} with {} bytes{} on {:?}, whose word is {:#x} and fill {fill}, and was not woken",
                        r.thread,
                        n as u32,
                        if n & crate::object::CAPPED != 0 { " (capped)" } else { "" },
                        on.obj,
                        sig
                    ));
                }
                ObsKind::Mask(m) if sig & m != 0 => {
                    return Err(alloc::format!(
                        "thread {} waits for {m:#x} on {:?}, whose word is {:#x}, and was not woken",
                        r.thread,
                        on.obj,
                        sig
                    ));
                }
                ObsKind::Call(t)
                    if sig & abi::signals::PEER_CLOSED != 0 || self.obs_call_replied(on.obj, t) =>
                {
                    return Err(alloc::format!(
                        "thread {} waits for the reply of call {t} on {:?}, which came or whose peer went, and was not woken",
                        r.thread,
                        on.obj
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Audit: each live object's stored word is what its state derives (a registry that observes), every list holds exactly the registered records of
    /// its object, in both directions, the `Call` map names exactly the `Call` registrations, and no wake was lost.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
    pub fn obs_audit(&self) -> Result<(), alloc::string::String> {
        if self.obs_lost() != 0 {
            return Err("a wake found no room in the answer".into());
        }
        let mut listed = 0usize;
        for i in 0..self.cells.len() {
            // (the slot's list, and a port's under its second lock)
            let port = self
                .at(i as u32, |s| s.obj.as_ref().is_some_and(|o| o.is_port()))
                .unwrap_or(false);
            let Some((sig, ol)) = self.at(i as u32, |s| (s.sig, s.ol)) else {
                continue;
            };
            let mut lists = alloc::vec![(sig, ol, false)];
            if port {
                let qs = self
                    .live_at(i)
                    .and_then(|id| self.with_q(id, |q| T::q_list(q).map(|(ol, sig)| (*sig, *ol))))
                    .flatten();
                if let Some((qsig, qol)) = qs {
                    if let Some(first) = lists.first_mut() {
                        first.0 = qsig;
                    }
                    lists.push((qsig, qol, true));
                }
            }
            let sig = lists.first().map_or(sig, |l| l.0);
            if let Some(id) = self.live_at(i) {
                if let Some(w) = self.derived_word(id) {
                    if w != sig {
                        return Err(alloc::format!(
                            "{id:?}: the stored word is {:#x}, its state derives {w:#x}",
                            sig
                        ));
                    }
                }
                // (D32: the stored fill is what the state derives too, for an object that is not a port)
                if !port {
                    if let (Some(d), Some(f)) = (
                        derived_shown_in(&*self.cells, id),
                        self.at(i as u32, |s| s.fill),
                    ) {
                        if d.fill != f {
                            return Err(alloc::format!(
                                "{id:?}: the stored fill is {f}, its state derives {}",
                                d.fill
                            ));
                        }
                    }
                }
            }
            for (_, ol, q) in lists {
                listed = listed.saturating_add(self.audit_list(i, ol, q)?);
            }
            if port {
                listed = listed.saturating_add(self.audit_buckets(i)?);
            }
        }
        if listed != self.obs_len() {
            return Err("the lists and the count disagree".into());
        }
        let waiting = self
            .used_recs()
            .filter(|(_, r)| {
                matches!(
                    r.on,
                    Some(On {
                        kind: ObsKind::Call(_),
                        ..
                    })
                )
            })
            .count();
        let mut named = 0usize;
        for i in 0..self.cells.len() {
            let Some(end) = self.live_at(i) else { continue };
            // (the end's waiters, copied under its lock: the records are looked at after it is let go)
            let ents: alloc::vec::Vec<(u64, u32)> = self
                .with_obj(end, |o| {
                    o.call_map_ref()
                        .map(|m| m.iter().map(|(&id, c)| (id, c.waiter)).collect())
                        .unwrap_or_default()
                })
                .unwrap_or_default();
            for (id, waiter) in ents {
                if waiter == NIL {
                    continue;
                }
                match self
                    .shared
                    .recs
                    .get(waiter)
                    .filter(|r| r.thread != u64::MAX)
                {
                    Some(r) => match r.on {
                        Some(On {
                            obj,
                            kind: ObsKind::Call(t),
                            ..
                        }) if obj == end && t == id => {}
                        _ => {
                            return Err(
                                "the call map names a record that does not wait for it".into()
                            )
                        }
                    },
                    None => return Err("the call map names a record that does not exist".into()),
                }
                named = named.saturating_add(1);
            }
        }
        if waiting != named {
            return Err("the call map and the registrations disagree".into());
        }
        Ok(())
    }

    /// The buckets of the port in slot `i`: the mask names the lists that hold a record, and every record on one is filed there. How many they hold.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
    #[allow(clippy::indexing_slicing)] // INVARIANT: p < PRIO_BUCKETS
    fn audit_buckets(&self, i: usize) -> Result<usize, alloc::string::String> {
        let Some((mask, heads)) = self
            .live_at(i)
            .and_then(|id| {
                self.with_q(id, |q| {
                    T::q_port(q).map(|r| (r.waiters.buckets.mask, r.waiters.buckets.heads))
                })
            })
            .flatten()
        else {
            return Ok(0);
        };
        let mut listed = 0usize;
        for (p, &head) in heads.iter().enumerate() {
            if (head != NIL) != (mask & (1u64 << p) != 0) {
                return Err(alloc::format!("port {i}: the mask and bucket {p} disagree"));
            }
            let (mut cur, mut tail, mut steps) = (head, NIL, 0usize);
            while cur != NIL {
                if self.shared.recs.bucket(cur) as usize != p {
                    return Err(alloc::format!(
                        "port {i}: a record in bucket {p} names another"
                    ));
                }
                steps = steps.saturating_add(1);
                if steps > self.shared.recs.capacity() {
                    return Err("a bucket loops".into());
                }
                tail = cur;
                cur = self.shared.recs.next(cur);
            }
            listed = listed.saturating_add(self.audit_list(i, ObsList { head, tail }, true)?);
        }
        Ok(listed)
    }

    /// One list of slot `i` (`q`: kept under its second lock): every record on it is registered on that object, linked both ways, and the tail is right. How
    /// many it holds.
    #[allow(clippy::large_stack_frames)] // KT13: boot or test only, on a stack nothing else is under (an invariant check of the tests)
    fn audit_list(&self, i: usize, ol: ObsList, q: bool) -> Result<usize, alloc::string::String> {
        let mut listed = 0usize;
        let (mut cur, mut prev) = (ol.head, NIL);
        while cur != NIL {
            let Some(r) = self.shared.recs.get(cur).filter(|r| r.thread != u64::MAX) else {
                return Err("a list names a record that does not exist".into());
            };
            let Some(on) = r.on else {
                return Err(alloc::format!(
                    "thread {} is listed, not registered",
                    r.thread
                ));
            };
            if on.obj.index() as usize != i || r.q != q {
                return Err(alloc::format!("thread {} is on the wrong list", r.thread));
            }
            if r.prev != prev {
                return Err(alloc::format!("thread {} has a broken back link", r.thread));
            }
            if r.thread == u64::MAX {
                return Err(alloc::format!("a free record {cur} is on a list"));
            }
            if !self.is_alive(on.obj) {
                return Err(alloc::format!("thread {} waits on a dead object", r.thread));
            }
            listed = listed.saturating_add(1);
            prev = cur;
            cur = r.next;
            if listed > self.shared.recs.capacity() {
                return Err("a list loops".into());
            }
        }
        if prev != ol.tail {
            return Err(alloc::format!("list {i} has the wrong tail"));
        }
        Ok(listed)
    }

    /// The records handed out so far, with their indexes (audits and reports).
    fn used_recs(&self) -> impl Iterator<Item = (u32, Rec)> + '_ {
        (0..self.shared.recs.capacity() as u32)
            .filter_map(|i| self.shared.recs.get(i).map(|r| (i, r)))
            .filter(|(_, r)| r.thread != u64::MAX)
    }
}

/// `Registry::derived_word` over the cells alone.
pub(crate) fn derived_word_in<T: Object>(cells: &dyn SlotCells<T>, id: ObjId) -> Option<u32> {
    derived_shown_in(cells, id).map(|s| s.word)
}

/// The signal word and the fill `o` shows from its own state and its peer's, derived together (D32).
pub(crate) fn shown_of<T: Object>(o: &T, peer: Option<&T>) -> Shown {
    Shown {
        word: o.signal_word(peer),
        fill: o.fill(peer),
    }
}

/// `Registry::derived_word` with the fill (D32): both derived in one take of the object's lock and its peer's.
pub(crate) fn derived_shown_in<T: Object>(cells: &dyn SlotCells<T>, id: ObjId) -> Option<Shown> {
    // (the object and its peer under their locks, the lower first: its word follows its peer's state; a port's, under its second lock)
    let (peer, port) = crate::object::with_obj_in(cells, id, |o| (o.peer(), o.is_port()))?;
    if port {
        return crate::object::with_q_in(cells, id, |q| T::q_word(q))
            .flatten()
            .map(|word| Shown { word, fill: 0 });
    }
    match peer {
        Some(p) if p != id => crate::object::slot_pair(cells, id, p, |a, b| {
            let a = a.and_then(|s| s.obj.as_ref())?;
            let b = b.and_then(|s| s.obj.as_ref());
            Some(shown_of(a, b))
        }),
        _ => crate::object::with_obj_in(cells, id, |o| shown_of(o, None)),
    }
}

/// `Registry::stored_signals` over the cells alone.
pub(crate) fn stored_signals_in<T: Object>(cells: &dyn SlotCells<T>, id: ObjId) -> Option<u32> {
    if crate::object::with_obj_in(cells, id, |o| o.is_port())? {
        return crate::object::with_q_in(cells, id, |q| T::q_list(q).map(|(_, sig)| *sig))
            .flatten();
    }
    crate::object::with_slot_in(cells, id, |s| s.sig)
}

/// Does the predicate of `kind` hold of an object whose stored word is `word` (and, for a `Call`, whose end's map is `map`)? What a waiter would be woken
/// for (`Obs::eval_in`, `call_wake_in`): a registration asks it under the list's lock, so a record is never appended to wait for what is already
/// true. A call is met when its peer is gone, its reply is staged and no read of it holds it, or **its record is gone** (the call is over: nothing is
/// left to wait for).
pub(crate) fn met(kind: ObsKind, shown: Shown, map: Option<&CallMap>) -> bool {
    let word = shown.word;
    match kind {
        ObsKind::Mask(m) | ObsKind::Poller(m) => word & m != 0,
        ObsKind::Count(m, n) => shown.for_min(n) & m != 0,
        ObsKind::Call(id) => {
            word & abi::signals::PEER_CLOSED != 0
                || map.is_none_or(|m| m.get(&id).is_none_or(CallRec::replied))
        }
    }
}

/// Which list a record is unlinked from: the slot's index and whether it is the list kept under the second lock (a port's).
#[derive(Clone, Copy, Debug)]
struct ListOf {
    index: u32,
    q: bool,
}

/// `View::call_remove`'s work under the end's lock (a frame of its own: KT13): the record out of the end's map, with its waiter's registration, off the list of parked
/// calls, a staged reply swapped into `out`. Whether there was a record.
#[inline(never)]
fn remove_call_in<T: Object>(
    obs: &mut Obs<'_>,
    s: &mut Slot<T>,
    (end, id): (ObjId, u64),
    observing: bool,
    out: &mut CallEnded,
) -> bool {
    out.job = s.job();
    let Slot { ol, obj, .. } = s;
    let Some(map) = obj.as_mut().and_then(|o| o.call_map()) else {
        return false;
    };
    let Some(rec) = map.get_mut(&id) else {
        return false;
    };
    if out.parked_only && !rec.is_parked() {
        return false;
    }
    let waiter = rec.waiter;
    let replied = matches!(rec.state, CallState::Replied);
    out.cost = 0;
    if replied {
        // (swapped, not moved: the record keeps the empty message and is discarded next, with nothing to free under the lock)
        core::mem::swap(&mut rec.reply, &mut out.reply);
        out.cost = out.reply.charged();
        map.replied_sub();
    }
    map.park_unlink(id);
    map.discard(&id);
    if observing && waiter != NIL {
        let of = ListOf {
            index: end.index(),
            q: false,
        };
        // (a record that was woken is not on the list: `unregister_in` leaves one that is on no list of this object alone)
        if obs.recs.get(waiter).is_some_and(|r| {
            r.on.is_some_and(|on| on.obj == end && on.kind == ObsKind::Call(id))
        }) {
            obs.unregister_in(ol, None, waiter, of);
        }
    }
    true
}

/// `View::obs_through`'s walk of one list: the records registered on `obj` (`gen`) through handle `handle` of table `table` are removed and woken.
fn wake_through(
    obs: &mut Obs<'_>,
    ol: &mut ObsList,
    mut map: Option<&mut CallMap>,
    of: ListOf,
    (gen, table, handle): (u64, u64, u64),
) {
    let mut cur = ol.head;
    while cur != NIL {
        let Some(r) = obs.recs.get(cur) else {
            break;
        };
        let at = cur;
        cur = r.next;
        if r.on.is_some_and(|on| {
            on.obj.gen() == gen && on.via.table == table && on.via.handle == handle
        }) {
            obs.unregister_in(ol, map.as_deref_mut(), at, of);
            obs.collect(at, r.thread);
        }
    }
}

/// What `View::with_list` runs on a list: the observer state, the list, its stored word and its end's call map.
type ListFn<'a> = dyn FnMut(&mut Obs<'_>, &mut ObsList, &mut u32, Option<&mut CallMap>) + 'a;

/// Take record `rec` (whose links are `prev` and `next`) off `list`: it is registered no more.
fn unlink(recs: &RecArena, list: &mut ObsList, rec: u32, prev: u32, next: u32) {
    if prev != NIL {
        recs.set_next(prev, next);
    } else {
        list.head = next;
    }
    if next != NIL {
        recs.set_prev(next, prev);
    } else {
        list.tail = prev;
    }
    recs.set_on(rec, None);
    recs.set_q(rec, false);
    recs.set_next(rec, NIL);
    recs.set_prev(rec, NIL);
}

/// A record read to be on a list it is not on (a defect: OSP4 review finding 6). Cold, a frame of its own (KT13).
#[cold]
#[inline(never)]
fn not_on_list(obj: ObjId, q: bool, of: ListOf) {
    debug_assert!(
        false,
        "a record is unlinked from a list it is not on ({obj:?}, q {q}, from slot {} q {})",
        of.index, of.q
    );
}

/// Take one from `a`, not below zero.
fn sat_dec(a: &AtomicUsize) {
    let mut n = a.load(Relaxed);
    while n > 0 {
        match a.compare_exchange_weak(n, n.saturating_sub(1), Relaxed, Relaxed) {
            Ok(_) => return,
            Err(m) => n = m,
        }
    }
}

/// The ports the registry's answers make room for beyond the live ones when the full path makes a port (OSP5): the next ports can be made with no
/// the full path ([`ObsCounters::port_made`]).
const PORT_ROOM_AHEAD: usize = 32;

/// Make `n` roomy enough for `threads` admitted threads and `ports` live ports (it allocates only to grow).
#[inline(never)]
fn fit(n: &mut Notify, threads: usize, ports: usize) -> Result<(), NoMem> {
    n.threads
        .try_reserve(threads.saturating_sub(n.threads.len()))?;
    n.ports.try_reserve(ports.saturating_sub(n.ports.len()))?;
    Ok(())
}

impl Obs<'_> {
    /// The records on `list` (an object's, its lock held) whose predicate `word` meets are taken off the list (and their call chains in `map`, the end's) and
    /// their threads collected. Takes no lock.
    #[inline(never)]
    fn eval_in(
        &mut self,
        list: &mut ObsList,
        mut map: Option<&mut CallMap>,
        id: ObjId,
        q: bool,
        shown: Shown,
    ) {
        let word = shown.word;
        let of = ListOf {
            index: id.index(),
            q,
        };
        let mut cur = list.head;
        while cur != NIL {
            let Some(r) = self.recs.get(cur) else {
                break;
            };
            let at = cur;
            cur = r.next;
            let Some(on) = r.on else { continue };
            // (D32: the word a waiter with a byte count is told is the one its own count makes of the object's, and it is what the latch records)
            let seen = match on.kind {
                ObsKind::Count(_, n) => shown.for_min(n),
                _ => word,
            };
            let hit = match on.kind {
                ObsKind::Mask(m) | ObsKind::Count(m, _) => seen & m != 0,
                // (never on a list: a port's waiters are in its buckets)
                ObsKind::Poller(_) => false,
                ObsKind::Call(_) => word & abi::signals::PEER_CLOSED != 0,
            };
            if hit {
                // (OLF5: a `Mask` waiter is told the word that matched it, whatever the signal is when it runs; only a match writes one. Before the
                // unlink, whose store the waiter's look with no lock pairs with. The negative control `fault-wait-no-latch` records nothing)
                if matches!(on.kind, ObsKind::Mask(_) | ObsKind::Count(..))
                    && !cfg!(feature = "fault-wait-no-latch")
                {
                    self.recs.set_matched(at, seen);
                }
                self.unregister_in(list, map.as_deref_mut(), at, of);
                self.collect(at, r.thread);
            }
        }
    }

    /// Record `rec` (on `list`) off the list, and off its call chain in `map` (the end's); what it waited on. Takes no lock: the caller holds the list's.
    /// `of` names the list (`ListOf`): a record that is not registered on it (its `on` names another object, or the other of an object's two lists:
    /// a record read with no lock that has moved since) is left alone and `None` returned (OSP4 review, finding 6).
    fn unregister_in(
        &mut self,
        list: &mut ObsList,
        map: Option<&mut CallMap>,
        rec: u32,
        of: ListOf,
    ) -> Option<On> {
        let r = self.recs.get(rec)?;
        let on = r.on?;
        if on.obj.index() != of.index || r.q != of.q {
            not_on_list(on.obj, r.q, of);
            return None;
        }
        unlink(self.recs, list, rec, r.prev, r.next);
        self.registered_sub();
        if let (ObsKind::Call(id), Some(map)) = (on.kind, map) {
            // (the call's record no longer names a waiter; the call may have ended, and its record with it)
            if let Some(c) = map.get_mut(&id) {
                if c.waiter == rec {
                    c.waiter = NIL;
                }
            }
        }
        Some(on)
    }

    fn registered_sub(&self) {
        sat_dec(&self.oc.registered);
    }

    /// Record `rec` at the tail of `list`, registered. Takes no lock: the caller holds the list's.
    fn append_in(&mut self, list: &mut ObsList, rec: u32) {
        let tail = list.tail;
        self.recs.set_prev(rec, tail);
        self.recs.set_next(rec, NIL);
        if tail != NIL {
            self.recs.set_next(tail, rec);
        } else {
            list.head = rec;
        }
        list.tail = rec;
        self.oc.registered.fetch_add(1, Relaxed);
    }

    /// The waiter of call `id` on the end in hand woken (its lock held): its registration is taken off the end's list and its thread collected, in the take that
    /// staged the reply. A call with no waiter registered (it is not asleep, or not yet) is left: it finds the reply when it looks.
    pub(crate) fn call_wake_in<T: Object>(&mut self, slot: &mut Slot<T>, end: ObjId, id: u64) {
        if !self.oc.on() {
            return;
        }
        let Slot { ol, obj, .. } = slot;
        let Some(map) = obj.as_mut().and_then(|o| o.call_map()) else {
            return;
        };
        let Some(rec) = map
            .get_mut(&id)
            .map(|c| core::mem::replace(&mut c.waiter, NIL))
        else {
            return;
        };
        if rec == NIL {
            return;
        }
        let Some(r) = self.recs.get(rec) else {
            return;
        };
        // (off the list: the record may have been taken off by a wake of another kind meanwhile, then it is not on it. It is this call's registration on this end,
        // not another's the thread's single record has moved to since: the record names a waiter, which a registration of the thread's does not make true alone)
        if r.on
            .is_some_and(|on| on.obj == end && on.kind == ObsKind::Call(id))
        {
            unlink(self.recs, ol, rec, r.prev, r.next);
            self.registered_sub();
            self.collect(rec, r.thread);
        }
    }

    /// Record `rec`'s thread is to be woken: into the answer's vector, or, with no room there, the record onto the answer's chain (the caller drains it
    /// after its locks, [`Answer::drain_wakes`]). The record is off its object's list, so the wake must not be dropped: a call's section is fitted at its
    /// start and a thread admitted after it has no room there. Allocates nothing on the chain and takes no lock (legal in an interrupt, X8).
    fn collect(&mut self, rec: u32, thread: Tid) {
        let t = &mut self.ans.notify.threads;
        if t.len() < t.capacity() {
            t.try_push(thread).reserved();
        } else if self.ans.own && t.try_reserve(1).is_ok() {
            // (ORG4: an admission made in a call's own section made its room there, not here: the registry's own answer grows by one)
            t.try_push(thread).reserved();
        } else if self.recs.wake_chain_claim(rec) {
            match self.ans.wake_tail {
                NIL => self.ans.wake_head = rec,
                tail => self.recs.set_wake_next(tail, rec),
            }
            self.ans.wake_tail = rec;
        }
    }

    /// Port `port`'s ready list changed: it is named in the answer (once). A hint: with no room it is not named (the registry's own answer counts that
    /// as lost, its room being every live port's).
    fn port_changed(&mut self, port: ObjId) {
        let p = &mut self.ans.notify.ports;
        if p.contains(&port) {
            return;
        }
        if p.len() < p.capacity() {
            p.try_push(port).reserved();
        } else if self.ans.own {
            if p.try_reserve(1).is_ok() {
                p.try_push(port).reserved();
            } else {
                self.oc.lost.fetch_add(1, Relaxed);
            }
        }
    }

    /// `n` units of port work (OF3).
    fn port_units(&self, n: usize) {
        self.units.fetch_add(n as u64, Relaxed);
    }
}

impl<'a, T: Object> crate::object::ObjsCx<'a, T> {
    /// A view of this registry over its own answer (the `&mut` paths, on the full path).
    pub fn view(&mut self) -> View<'_, T> {
        View {
            shared: &self.reg.shared,
            timers: &self.reg.timers,
            ans: &mut self.sec.ans,
        }
    }

    /// The references a call over this registry's own view left for release (`Answer::release`: a read's put-back whose end went meanwhile), released.
    pub fn release_noted(&mut self) {
        if self.sec.ans.release.is_empty() {
            return;
        }
        // (one at a time, so that the list keeps its room: a thread's own section cannot make it again, WN5)
        while let Some(o) = self.sec.ans.pop_release() {
            self.release(o);
        }
    }

    /// Turn observing on: the stored words of the live objects are brought up to date (without a notification), and from here every mutation settles.
    /// Fails without memory for the room of the live ports and the answers. (The kernel's registry observes from `prealloc`; a test's calls this.)
    pub fn obs_enable(&mut self) -> Result<(), NoMem> {
        if self.observing() {
            return Ok(());
        }
        let mut ports = 0usize;
        for i in 0..self.reg.cells.len() {
            if self
                .at(i as u32, |s| s.obj.as_ref().is_some_and(|o| o.is_port()))
                .unwrap_or(false)
            {
                ports = ports.saturating_add(1);
            }
        }
        let oc = self.reg.shared.obs_counters();
        oc.ports.store(ports, Relaxed);
        let spares = SPARES.max(crate::harts::boot_harts().saturating_add(1));
        self.sec.spares.try_reserve(spares)?;
        // (OSP5: room for `PORT_ROOM_AHEAD` ports more, so the first ports made with no `OBJ0` find it, `ObsCounters::port_made`)
        self.sec.fill_spares(
            spares,
            self.reg.shared.obs_counters().threads.load(Relaxed),
            ports.saturating_add(PORT_ROOM_AHEAD),
        )?;
        self.note_port_room();
        self.reg.shared.obs_counters().on.store(true, Relaxed);
        for i in 0..self.reg.cells.len() {
            let Some(id) = self.live_at(i) else { continue };
            let shown = self.derived_shown(id).unwrap_or_default();
            self.store_word(id, shown);
        }
        Ok(())
    }

    /// Make a thread known (an R point: no memory is `NoMem`, and nothing has changed): the index of its wait record, which the caller keeps (the kernel's
    /// own thread's wait keeps it for the wait; a user thread is made with its record, `Shared::obs_take`: there is no map from a thread to its record, ORG2). The answers' room for it is made first, here, for the
    /// section's answer (a converted call's is fitted from the counters at its start, `Answer::fit`); the record itself is [`Shared::obs_admit`]'s (one
    /// compare-and-swap on the free stack, no lock). `NoMem` when every record is in use (the table is sized for the thread backstop).
    pub fn obs_admit(&mut self, thread: Tid) -> Result<u32, NoMem> {
        // (the host tests admit a thread again and again: theirs is idempotent. The kernel keeps the record in the thread's own and admits once.)
        #[cfg(feature = "std-cells")]
        if let Some(rec) = self.obs_rec_of(thread) {
            return Ok(rec);
        }
        let admitted = self
            .reg
            .shared
            .obs_counters()
            .threads
            .load(Relaxed)
            .saturating_add(1);
        if self.reg.shared.obs_counters().on() {
            let ports = self.reg.shared.obs_counters().ports.load(Relaxed);
            self.sec.refit(admitted, ports)?;
        }
        self.reg.shared.obs_admit(thread)
    }

    /// Record `rec` (admitted) waits for `kind` on `obj`, through `via`, replacing any earlier registration of its own ([`View::register`] over the
    /// section's answer). `Err`: no room for a `Call`'s map entry, or the registry does not observe.
    pub fn obs_register_rec(
        &mut self,
        rec: u32,
        obj: ObjId,
        kind: ObsKind,
        via: Via,
    ) -> Result<bool, NoMem> {
        if !self.observing() {
            return Err(NoMem);
        }
        Ok(self.view().register(rec, obj, kind, via)?)
    }

    /// [`ObjsCx::obs_register_rec`] for a thread, found by a scan (the host tests').
    #[cfg(feature = "std-cells")]
    pub fn obs_register(
        &mut self,
        thread: Tid,
        obj: ObjId,
        kind: ObsKind,
        via: Via,
    ) -> Result<bool, NoMem> {
        let Some(rec) = self.obs_rec_of(thread) else {
            debug_assert!(false, "a thread registers only after it is admitted");
            return Err(NoMem);
        };
        self.obs_register_rec(rec, obj, kind, via)
    }

    /// Whether the call is on a thread's own section ([`Section::new_own`]).
    pub fn on_own_section(&self) -> bool {
        self.sec.own_of_thread
    }

    /// The call is about to sleep (a registered waiter): the room its section holds for wakes goes back (`Section::idle`), so that the threads asleep in calls hold none.
    pub fn obs_idle(&mut self) {
        self.sec.idle();
    }

    /// The call is awake: the room for the wakes and notes it may make is made again, once (WN6; no lock is held). `Err`: the heap has none now, and
    /// a reply that needs the room is not taken ([`Answer::take_refused`]), so a removed-handle note the rest of the call makes always has its room (K22).
    ///
    /// # Errors
    /// `NoMem` when the heap has no room for the section's buffers.
    pub fn obs_awake(&mut self) -> Result<(), NoMem> {
        // (a thread's own section gave nothing back, and is never fitted: WN3)
        if self.sec.own_of_thread {
            return Ok(());
        }
        self.sec.fit_call(&self.reg.shared)
    }

    /// The thread of record `rec` was woken another way (a timeout, a kill, or it finished): its registration goes. Whether it had one.
    pub fn obs_forget_rec(&mut self, rec: u32) -> bool {
        self.view().forget(rec)
    }

    /// [`ObjsCx::obs_forget_rec`] for a thread, found by a scan (the host tests').
    #[cfg(feature = "std-cells")]
    pub fn obs_forget(&mut self, thread: Tid) -> bool {
        match self.obs_rec_of(thread) {
            Some(rec) => self.obs_forget_rec(rec),
            None => false,
        }
    }

    /// The thread ended: its record goes, and any registration it still had.
    pub fn obs_retire_rec(&mut self, rec: u32) {
        self.obs_forget_rec(rec);
        self.reg.shared.obs_retire(rec);
    }

    /// [`ObjsCx::obs_retire_rec`] for a thread, found by a scan (the host tests').
    #[cfg(feature = "std-cells")]
    pub fn obs_retire(&mut self, thread: Tid) {
        if let Some(rec) = self.obs_rec_of(thread) {
            self.obs_retire_rec(rec);
        }
    }

    /// Room for one more port's notice (an R point of `port_create`): the answer can then name every live port. A no-op when not observing.
    pub fn obs_port_made(&mut self) -> Result<(), NoMem> {
        if !self.observing() {
            return Ok(());
        }
        let oc = self.reg.shared.obs_counters();
        let want = oc.ports.load(Relaxed).saturating_add(1);
        // (OSP5: room for `PORT_ROOM_AHEAD` ports more than this one, so the ports made next with no `OBJ0` find it, `ObsCounters::port_made`)
        let (t, room) = (
            oc.threads.load(Relaxed),
            want.saturating_add(PORT_ROOM_AHEAD),
        );
        fit(&mut self.sec.ans.notify, t, room)?;
        for n in self.sec.spares.iter_mut() {
            fit(n, t, room)?;
        }
        self.note_port_room();
        // (lock-free creations count their ports with a compare-and-swap: this one's is an add, so none is lost)
        oc.ports.fetch_add(1, Relaxed);
        Ok(())
    }

    /// Store the ports the registry's own answer and every spare it holds have room to name (`ObsCounters::port_room`, OSP5). A spare handed out
    /// (`take_notify`) is fitted again when it comes back (`recycle_notify`).
    fn note_port_room(&self) {
        let mut room = self.sec.ans.notify.ports.capacity();
        for n in self.sec.spares.iter() {
            room = room.min(n.ports.capacity());
        }
        self.reg
            .shared
            .obs_counters()
            .port_room
            .store(room, Relaxed);
    }

    /// The answer so far (the threads to wake, the ports that changed), emptied here: what comes next collects in an emptied answer of its own (a spare),
    /// so a section that starts before this one's wakes are made loses none. Give it back with `recycle_notify` once acted on. At most `SPARES` answers
    /// may be outstanding.
    pub fn take_notify(&mut self) -> Notify {
        let next = match self.sec.spares.pop() {
            Some(n) => n,
            None => {
                debug_assert!(
                    false,
                    "more answers outstanding than the registry has spares"
                );
                self.reg.shared.obs_counters().lost.fetch_add(1, Relaxed);
                Notify::default()
            }
        };
        core::mem::replace(&mut self.sec.ans.notify, next)
    }

    /// The answer, emptied, for a later section's use. (Its room is topped up if a thread or a port was made while it was out, which allocates only
    /// then.)
    pub fn recycle_notify(&mut self, mut n: Notify) {
        n.threads.clear();
        n.ports.clear();
        if self.sec.spares.len() >= self.sec.spares.capacity() {
            return;
        }
        let oc = self.reg.shared.obs_counters();
        // (OSP5: fitted for the room lock-free port creations may count up to, `port_room`, not only for the ports live now)
        let (t, p) = (
            oc.threads.load(Relaxed),
            oc.ports.load(Relaxed).max(oc.port_room.load(Relaxed)),
        );
        // (kept even when its room could not be topped up: a spare short of room is counted as lost wakes by the audit, a spare dropped is every later
        // section's)
        let _ = fit(&mut n, t, p);
        let short = n.ports.capacity() < oc.port_room.load(Relaxed);
        self.sec.spares.try_push(n).reserved();
        if short {
            self.note_port_room();
        }
    }

    /// Is anything waiting to be taken?
    pub fn notify_pending(&self) -> bool {
        !self.sec.ans.notify.is_empty()
    }

    /// `View::settle`.
    pub fn settle(&mut self, id: ObjId) {
        self.view().settle(id);
    }

    /// `View::settle_asserting`.
    pub fn settle_asserting(&mut self, id: ObjId, bits: u32) {
        self.view().settle_asserting(id, bits);
    }

    /// `View::settle_with_peer`.
    pub fn settle_with_peer(&mut self, id: ObjId, peer: Option<ObjId>, bits: u32) {
        self.view().settle_with_peer(id, peer, bits);
    }

    /// `View::with_pair_settled`.
    pub(crate) fn with_pair_settled<R>(
        &mut self,
        id: ObjId,
        peer: Option<ObjId>,
        f: impl FnOnce(&SettleCx<'_, T>, &mut Slot<T>, Option<&mut Slot<T>>) -> Settled<R>,
    ) -> Option<R> {
        self.view().with_pair_settled(id, peer, f)
    }

    /// `View::settle_port`.
    pub fn settle_port(&mut self, port: ObjId) {
        self.view().settle_port(port);
    }

    /// `View::with_port_settled`.
    pub fn with_port_settled<R>(
        &mut self,
        port: ObjId,
        f: impl FnOnce(&mut T::Q) -> R,
    ) -> Option<R> {
        self.view().with_port_settled(port, f)
    }

    /// `View::call_remove`.
    pub fn obs_call_remove(&mut self, end: ObjId, id: u64) -> Option<CallEnded> {
        let mut out = CallEnded::new();
        self.view()
            .call_remove(end, id, &mut out, &mut |_, _| {})
            .then_some(out)
    }
}
