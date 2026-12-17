//! The rules of pager-backed memory (MM9, KERNEL-V1-SPEC 4.4; OMM1): which page of a pager's VMOs is asked for, which threads wait for it, and what
//! ends a wait. Pure: the kernel blocks and wakes the threads, keeps the list (`klock::waitlist`, an intrusive list of nodes on the waiters' own stacks,
//! under the pager object's `OBJ`) and writes the request messages; this decides what is requested (once per page, not once per waiter), who a supply,
//! a failure or the pager's death ends, and that every waiter is ended exactly once.
//!
//! The rules are functions over [`Waiters`], an abstract sequence of waiter records in the order they linked (oldest first), so the host tests run them
//! over a `Vec` model ([`VecWaiters`]) and over the real list alike.
//!
//! * **Once per page.** The first waiter of `(vmo, page)` links with its request **unsent** ([`REQ_UNSENT`]); a later one finds a linked waiter of the
//!   same key and links with **none**. "Requested" is derived: a linked waiter names the page.
//! * **Oldest first.** The list is the order of the requests: a flusher [`claim`]s the oldest unsent request (it becomes **sending**, [`REQ_SENDING`]),
//!   writes it with no lock held, and says how it went ([`claim_done`]): written (none) or not (unsent again: the channel is full). One claim at a time per
//!   pager ([`Waiters::claimed`]): a second flusher stops, so the requests go out in their order.
//! * **Cancel** (killed, interrupted): the node leaves; a request it carried (unsent or sending) passes to the next waiter of the page, if one.
//! * **End** (a supply, a failure, the pager's death, a shrink, a swap answer, a write that frees room): matching nodes leave, each with its result stored
//!   **last** (`Release`); their threads are copied out in batches of [`BATCH`] for the ender to wake once it let go of the lock. The ender never touches
//!   a node after its result: the waiter may free it as soon as it sees one.

use crate::aspace::VmoRef;
use crate::sched::Tid;
use crate::sync::{AtomicU32, Ordering};
use abi::status::Status;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize};

/// A request for the pager: the pages of `vmo` from `page`, one page (the pager may supply more).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    pub pager: u64,
    pub vmo: VmoRef,
    pub page: u64,
}

/// How a wait ended.
pub type Outcome = Result<(), Status>;

/// A node's request: none (a later waiter of a page already asked for, or a request written).
pub const REQ_NONE: u8 = 0;
/// A node's request: not written yet (the oldest waiter of its page, or one a cancel passed it to).
pub const REQ_UNSENT: u8 = 1;
/// A node's request: claimed by a flusher that writes it with no lock held.
pub const REQ_SENDING: u8 = 2;

/// The threads an ender copies out per hold of the pager's lock (it wakes them with the lock let go, then takes it again for the next).
pub const BATCH: usize = 16;

/// A wait's result word: 0 waiting, 1 supplied, `2 + |status code|` failed.
pub fn encode(o: Outcome) -> u32 {
    match o {
        Ok(()) => 1,
        Err(s) => (i64::from(s.code()).unsigned_abs() as u32).saturating_add(2),
    }
}

/// The outcome a result word says (`None`: still waiting).
pub fn decode(r: u32) -> Option<Outcome> {
    match r {
        0 => None,
        1 => Some(Ok(())),
        n => {
            let code = i32::try_from(n.saturating_sub(2))
                .map(|c| c.saturating_neg())
                .unwrap_or(i32::MIN);
            Some(Err(Status::from_code(code).unwrap_or(Status::BadState)))
        }
    }
}

/// One waiting thread's record: on its own stack for the length of its wait (`pager_wait`), linked into its pager's list and unlinked only under the
/// pager's `OBJ`, and never freed while linked (the waiter's exit always unlinks it, or finds it unlinked by an ender: its result is set). The links and
/// the request are written only under that lock (atomics read `Relaxed`, so the record is `Sync`); the result is the one word the waiter reads without
/// it (`Acquire`, after the ender's `Release`).
#[derive(Debug)]
pub struct WaitNode {
    tid: Tid,
    vmo: VmoRef,
    page: u64,
    req: AtomicU8,
    result: AtomicU32,
    prev: AtomicUsize,
    next: AtomicUsize,
    linked: AtomicBool,
}

impl WaitNode {
    /// The record of thread `tid`'s wait for `page` of `vmo` (linked by nobody yet).
    pub fn new(tid: Tid, vmo: VmoRef, page: u64) -> WaitNode {
        WaitNode {
            tid,
            vmo,
            page,
            req: AtomicU8::new(REQ_NONE),
            result: AtomicU32::new(0),
            prev: AtomicUsize::new(0),
            next: AtomicUsize::new(0),
            linked: AtomicBool::new(false),
        }
    }

    /// The waiting thread.
    pub fn tid(&self) -> Tid {
        self.tid
    }

    /// The page waited for: `(vmo, page)`.
    pub fn key(&self) -> (VmoRef, u64) {
        (self.vmo, self.page)
    }

    /// How the wait ended, if it has (`Acquire`: what the ender wrote before its store is seen; the node is unlinked and the waiter's own once this is
    /// `Some`).
    pub fn result(&self) -> Option<Outcome> {
        decode(self.result.load(Ordering::Acquire))
    }

    /// The raw result word (`Acquire`).
    pub fn result_word(&self) -> u32 {
        self.result.load(Ordering::Acquire)
    }

    /// The ender's store: the last touch of the node by anyone but its owner (`Release`).
    pub fn set_result(&self, r: u32) {
        self.result.store(r, Ordering::Release);
    }

    /// The node's request (under the pager's lock).
    pub fn req(&self) -> u8 {
        self.req.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Set the node's request (under the pager's lock).
    pub fn set_req(&self, r: u8) {
        self.req.store(r, core::sync::atomic::Ordering::Relaxed);
    }

    /// The address of the previous node (0: none). For the list's code, under the pager's lock.
    pub fn prev(&self) -> usize {
        self.prev.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// The address of the next node (0: none). For the list's code, under the pager's lock.
    pub fn next(&self) -> usize {
        self.next.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Set the previous link.
    pub fn set_prev(&self, prev: usize) {
        self.prev.store(prev, core::sync::atomic::Ordering::Relaxed);
    }

    /// Set the next link.
    pub fn set_next(&self, next: usize) {
        self.next.store(next, core::sync::atomic::Ordering::Relaxed);
    }

    /// Is the node on a list (under the pager's lock; and by its owner's drop, as a check)?
    pub fn is_linked(&self) -> bool {
        self.linked.load(core::sync::atomic::Ordering::Acquire)
    }

    /// Mark the node on a list or off it. For the list's code, under the pager's lock.
    pub fn set_linked(&self, on: bool) {
        self.linked.store(on, core::sync::atomic::Ordering::Release);
    }
}

impl Drop for WaitNode {
    /// A node is never freed while it is linked (the list would reach freed memory): a waiter that left without unlinking is a kernel bug, stopped here.
    fn drop(&mut self) {
        assert!(
            !self.linked.load(core::sync::atomic::Ordering::Acquire),
            "a pager waiter's node was freed while linked"
        );
    }
}

/// The head of a pager's list of waiters (in its object's body, under its `OBJ`): the oldest and the newest node's addresses (0: empty), and whether a
/// flusher holds the claim of a request it is writing. Plain words: the list's code (`klock::waitlist`) turns them back into nodes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WaitHead {
    pub first: usize,
    pub last: usize,
    pub claimed: bool,
}

impl WaitHead {
    /// An empty list.
    pub const fn new() -> WaitHead {
        WaitHead {
            first: 0,
            last: 0,
            claimed: false,
        }
    }

    /// No node linked.
    pub fn is_empty(&self) -> bool {
        self.first == 0
    }
}

/// A record of an intrusive list whose nodes live on their owners' stacks (`klock::waitlist::WaitList`): a pager's waiter ([`WaitNode`]) or a walk's
/// sleeper (`crate::fence::FenceSleeper`). The links are the neighbours' addresses (0: none), written only under the lock that guards the list's head
/// ([`WaitHead`]).
pub trait ListNode {
    /// The address of the previous node (0: none).
    fn prev(&self) -> usize;
    /// The address of the next node (0: none).
    fn next(&self) -> usize;
    /// Set the previous link.
    fn set_prev(&self, a: usize);
    /// Set the next link.
    fn set_next(&self, a: usize);
    /// Is the node on a list?
    fn is_linked(&self) -> bool;
    /// Mark the node on a list or off it.
    fn set_linked(&self, on: bool);
}

impl ListNode for WaitNode {
    fn prev(&self) -> usize {
        WaitNode::prev(self)
    }
    fn next(&self) -> usize {
        WaitNode::next(self)
    }
    fn set_prev(&self, a: usize) {
        WaitNode::set_prev(self, a);
    }
    fn set_next(&self, a: usize) {
        WaitNode::set_next(self, a);
    }
    fn is_linked(&self) -> bool {
        WaitNode::is_linked(self)
    }
    fn set_linked(&self, on: bool) {
        WaitNode::set_linked(self, on);
    }
}

/// An abstract sequence of waiter records, oldest first: the rules below run over it (the kernel's is `klock::waitlist::WaitList`, a host test's a `Vec`).
/// Every `Id` given to a method is one the sequence handed out and is still linked, but for [`Waiters::end`], whose `id` was just unlinked, and
/// [`Waiters::push_back`], whose `id` is on no list.
pub trait Waiters {
    /// A record's name.
    type Id: Copy + Eq;
    /// The oldest record.
    fn first(&self) -> Option<Self::Id>;
    /// The record after `id`.
    fn next(&self, id: Self::Id) -> Option<Self::Id>;
    /// The record's thread and page: `(tid, vmo, page)`.
    fn node(&self, id: Self::Id) -> (Tid, VmoRef, u64);
    /// The record's request.
    fn req(&self, id: Self::Id) -> u8;
    /// Set the record's request.
    fn set_req(&mut self, id: Self::Id, r: u8);
    /// Link `id` (not on any list) as the newest.
    fn push_back(&mut self, id: Self::Id);
    /// Unlink `id`.
    fn unlink(&mut self, id: Self::Id);
    /// Store the result of `id`, which was unlinked: the last touch of the record.
    fn end(&mut self, id: Self::Id, result: u32);
    /// Does a flusher hold the pager's claim?
    fn claimed(&self) -> bool;
    /// Take or give back the claim.
    fn set_claimed(&mut self, on: bool);
}

/// The first linked record of `(vmo, page)`.
fn find_key<W: Waiters + ?Sized>(w: &W, key: (VmoRef, u64)) -> Option<W::Id> {
    let mut cur = w.first();
    while let Some(id) = cur {
        let (_, v, p) = w.node(id);
        if (v, p) == key {
            return Some(id);
        }
        cur = w.next(id);
    }
    None
}

/// Link `id` as the newest waiter: with its request **unsent** when no linked waiter names its page (the first: its request is to be written), with
/// **none** otherwise. Whether it carries the request.
pub fn link<W: Waiters + ?Sized>(w: &mut W, id: W::Id) -> bool {
    let (_, v, p) = w.node(id);
    let first = find_key(w, (v, p)).is_none();
    w.set_req(id, if first { REQ_UNSENT } else { REQ_NONE });
    w.push_back(id);
    first
}

/// The waiter `id` gives up (killed or interrupted): it leaves, and a request it carried (unsent, or sending: a flusher is writing it) passes to the next
/// waiter of its page, if one; with none, an unsent request is forgotten (nobody needs the page), and a sending one is the flusher's to finish.
pub fn cancel<W: Waiters + ?Sized>(w: &mut W, id: W::Id) {
    let (_, v, p) = w.node(id);
    let r = w.req(id);
    w.unlink(id);
    if r != REQ_NONE {
        if let Some(heir) = find_key(w, (v, p)) {
            w.set_req(heir, r);
        }
    }
}

/// The flusher's claim: the oldest request not written ([`REQ_UNSENT`]) becomes [`REQ_SENDING`], and the pager's claim is taken; the request's `(vmo,
/// page)` to write with no lock held. `None` when a claim is held already (the order of the requests is kept: the holder writes the oldest first) or no
/// request is unsent.
pub fn claim<W: Waiters + ?Sized>(w: &mut W) -> Option<(VmoRef, u64)> {
    if w.claimed() {
        return None;
    }
    let mut cur = w.first();
    while let Some(id) = cur {
        if w.req(id) == REQ_UNSENT {
            let (_, v, p) = w.node(id);
            // (the negative control `fault-pager-no-claim`: the request is copied and left unsent, so a second flusher writes it again)
            if !cfg!(feature = "fault-pager-no-claim") {
                w.set_req(id, REQ_SENDING);
                w.set_claimed(true);
            }
            return Some((v, p));
        }
        cur = w.next(id);
    }
    None
}

/// The flusher's write of its claimed request is over: `written` it went on the channel (the waiter that holds the request now has none), or it did not
/// (full, or no room in the pager's job: it is unsent again and waits for the next flush). A waiter that left meanwhile passed it on (`cancel`); with none
/// left, nothing is to do. The claim is given back.
pub fn claim_done<W: Waiters + ?Sized>(w: &mut W, key: (VmoRef, u64), written: bool) {
    if cfg!(feature = "fault-pager-no-claim") {
        // (the control's claim took nothing: the request is the oldest unsent of its page, marked written here)
        if written {
            let mut cur = w.first();
            while let Some(id) = cur {
                let (_, v, p) = w.node(id);
                if (v, p) == key && w.req(id) == REQ_UNSENT {
                    w.set_req(id, REQ_NONE);
                    return;
                }
                cur = w.next(id);
            }
        }
        return;
    }
    w.set_claimed(false);
    let mut cur = w.first();
    while let Some(id) = cur {
        if w.req(id) == REQ_SENDING {
            w.set_req(id, if written { REQ_NONE } else { REQ_UNSENT });
            return;
        }
        cur = w.next(id);
    }
}

/// End up to [`BATCH`] waits whose page `keep` selects, with `result` (see [`encode`]): each leaves the list, then its result is stored (the last touch),
/// and its thread is copied into `out`. How many were ended: the caller lets go of the lock, wakes them, and calls again while this returned a full batch.
pub fn end_where<W: Waiters + ?Sized>(
    w: &mut W,
    keep: &dyn Fn(VmoRef, u64) -> bool,
    result: u32,
    out: &mut [Tid; BATCH],
) -> usize {
    let mut n = 0usize;
    let mut cur = w.first();
    while let Some(id) = cur {
        if n >= BATCH {
            break;
        }
        // (the next is read before the node leaves: after `end` the node is not touched)
        cur = w.next(id);
        let (tid, v, p) = w.node(id);
        if keep(v, p) {
            w.unlink(id);
            w.end(id, result);
            if let Some(slot) = out.get_mut(n) {
                *slot = tid;
            }
            n = n.saturating_add(1);
        }
    }
    n
}

/// How many waiters are linked (a leak check, a report).
pub fn count<W: Waiters + ?Sized>(w: &W) -> usize {
    let mut n = 0usize;
    let mut cur = w.first();
    while let Some(id) = cur {
        n = n.saturating_add(1);
        cur = w.next(id);
    }
    n
}

/// Is a request waiting to be written (a waiter's 10 ms tick flushes then)?
pub fn has_unsent<W: Waiters + ?Sized>(w: &W) -> bool {
    let mut cur = w.first();
    while let Some(id) = cur {
        if w.req(id) == REQ_UNSENT {
            return true;
        }
        cur = w.next(id);
    }
    false
}

/// How many distinct pages the linked waiters ask for (a leak check: the requests pending), counted with no allocation.
pub fn pending_pages<W: Waiters + ?Sized>(w: &W) -> usize {
    let mut n = 0usize;
    let mut cur = w.first();
    while let Some(id) = cur {
        let (_, v, p) = w.node(id);
        // (counted at the first waiter of each page)
        if find_key(w, (v, p)) == Some(id) {
            n = n.saturating_add(1);
        }
        cur = w.next(id);
    }
    n
}

/// A model of [`Waiters`] over a `Vec` (the host tests' oracle, and the model checks'): records in an arena by index, the list a vector of indices.
#[derive(Debug, Default, Clone)]
pub struct VecWaiters {
    /// Every record ever made: `(tid, vmo, page, req, result)`.
    pub recs: alloc::vec::Vec<(Tid, VmoRef, u64, u8, u32)>,
    /// The linked records, oldest first.
    pub list: alloc::vec::Vec<usize>,
    pub claimed: bool,
}

impl VecWaiters {
    /// A record for `tid`'s wait for `(vmo, page)`, not linked: its index.
    pub fn make(&mut self, tid: Tid, vmo: VmoRef, page: u64) -> usize {
        self.recs.push((tid, vmo, page, REQ_NONE, 0));
        self.recs.len().saturating_sub(1)
    }

    /// The result word of record `i`.
    pub fn result(&self, i: usize) -> u32 {
        self.recs.get(i).map_or(0, |r| r.4)
    }

    /// Is record `i` linked?
    pub fn linked(&self, i: usize) -> bool {
        self.list.contains(&i)
    }
}

impl Waiters for VecWaiters {
    type Id = usize;
    fn first(&self) -> Option<usize> {
        self.list.first().copied()
    }
    fn next(&self, id: usize) -> Option<usize> {
        let at = self.list.iter().position(|&x| x == id)?;
        self.list.get(at.saturating_add(1)).copied()
    }
    fn node(&self, id: usize) -> (Tid, VmoRef, u64) {
        self.recs
            .get(id)
            .map_or((0, VmoRef::NONE, 0), |r| (r.0, r.1, r.2))
    }
    fn req(&self, id: usize) -> u8 {
        self.recs.get(id).map_or(REQ_NONE, |r| r.3)
    }
    fn set_req(&mut self, id: usize, r: u8) {
        if let Some(rec) = self.recs.get_mut(id) {
            rec.3 = r;
        }
    }
    fn push_back(&mut self, id: usize) {
        self.list.push(id);
    }
    fn unlink(&mut self, id: usize) {
        self.list.retain(|&x| x != id);
    }
    fn end(&mut self, id: usize, result: u32) {
        if let Some(rec) = self.recs.get_mut(id) {
            rec.4 = result;
        }
    }
    fn claimed(&self) -> bool {
        self.claimed
    }
    fn set_claimed(&mut self, on: bool) {
        self.claimed = on;
    }
}
