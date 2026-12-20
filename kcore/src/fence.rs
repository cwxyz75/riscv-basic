//! The threads a hold on a VMO holds off (T335 slice C, OD283, OD284; OMM2; NR2): their records and the rules of their list. A hold is a walk over the
//! VMO's mappings or a chunked range call (a decommit, a shrink, a memory-pressure drop). Pure: the kernel
//! keeps the list (`klock::waitlist::WaitList<FenceSleeper>`, an intrusive list of nodes on the sleepers' own stacks) in the fenced VMO's **family**,
//! under that family's `VMO` lock, beside the VMO's one holder (`Vmos::snapshot_fence`, `supply_hold`, `protect_begin`, `range_begin`; `Vmos::holder_view`)
//! and the VMO's own end counter (`Vmo::ended`) that a hold's last section bumps. It lends, sleeps and wakes; this decides who joins and who an
//! end collects.
//!
//! * **Join** ([`join`]), in one hold of the family's lock: a thread whose access or call was refused when the VMO's end counter was `seen` links its
//!   node only if the counter has not moved since (no hold ended: the one that refused it is still up, since its end bumps the counter in a hold of
//!   this same lock) and the VMO has a holder. So a sleeper either joins before the bump's hold, and the end's collection (a later hold) finds it, or it
//!   looks after the bump and sees the counter moved (P8).
//! * **End** ([`collect`]): after the walk's last section, up to `out.len()` linked nodes of the walk's VMOs leave, each marked woken **last**
//!   (`Release`): the sleeper may free its node as soon as it sees the mark. Their threads are copied out for the ender to wake with the lock let go.
//! * **Leave** ([`leave`]): the sleeper, after its sleep, under the family's lock: its node leaves if no end took it (a kill woke it).
//!
//! The rules run over [`Sleepers`], an abstract sequence of records, so the host model runs them over a `Vec` ([`VecSleepers`]) and the kernel over the
//! real list.

use crate::pager::ListNode;
use crate::sched::Tid;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The most sleepers an end copies out per hold of the family's lock (it wakes them with the lock let go, then takes it again for the next).
pub const BATCH: usize = 16;

/// One thread asleep on a walk's fence: on its own stack for the length of its wait (`user::fence::wait`), linked into the fenced VMO's family's list and
/// unlinked only under that family's lock, and never freed while linked (the sleeper's exit always unlinks it, or sees it unlinked by an end: `woken` set).
/// The links and `lent` are written only under that lock (atomics read `Relaxed`, so the record is `Sync`); `woken` is the one word the sleeper reads
/// without it (`Acquire`, after the end's `Release`).
#[derive(Debug)]
pub struct FenceSleeper {
    tid: Tid,
    vmo: crate::aspace::VmoRef,
    woken: AtomicBool,
    lent: AtomicBool,
    prev: AtomicUsize,
    next: AtomicUsize,
    linked: AtomicBool,
}

impl FenceSleeper {
    /// Thread `tid`'s record of a wait on the walk that fences VMO `vmo` (linked by nobody yet).
    pub fn new(tid: Tid, vmo: crate::aspace::VmoRef) -> FenceSleeper {
        FenceSleeper {
            tid,
            vmo,
            woken: AtomicBool::new(false),
            lent: AtomicBool::new(false),
            prev: AtomicUsize::new(0),
            next: AtomicUsize::new(0),
            linked: AtomicBool::new(false),
        }
    }

    /// The sleeping thread.
    pub fn tid(&self) -> Tid {
        self.tid
    }

    /// The fenced VMO.
    pub fn vmo(&self) -> crate::aspace::VmoRef {
        self.vmo
    }

    /// Has an end taken the node off its list (`Acquire`: the node is unlinked and the sleeper's own once this is true)?
    pub fn is_woken(&self) -> bool {
        self.woken.load(Ordering::Acquire)
    }

    /// The end's mark: the last touch of the node by anyone but its owner (`Release`).
    pub fn set_woken(&self) {
        self.woken.store(true, Ordering::Release);
    }

    /// Did the sleeper's lend to the walker go through when it joined (under the family's lock, or by the owner)?
    pub fn lent(&self) -> bool {
        self.lent.load(Ordering::Relaxed)
    }

    /// Record whether the join's lend went through (the owner, in the hold that linked it).
    pub fn set_lent(&self, on: bool) {
        self.lent.store(on, Ordering::Relaxed);
    }
}

impl ListNode for FenceSleeper {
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

impl Drop for FenceSleeper {
    /// A node is never freed while it is linked (the family's list would reach freed memory): a sleeper that left without unlinking is a kernel bug,
    /// stopped here.
    fn drop(&mut self) {
        assert!(
            !self.linked.load(Ordering::Acquire),
            "a fence sleeper's node was freed while linked"
        );
    }
}

/// An abstract sequence of sleepers' records, in no order that matters (the kernel's is `klock::waitlist::WaitList<FenceSleeper>`, which links at the
/// front so that its head is one word; the host model's a `Vec`). Every `Id` given to a method is linked, but for [`Sleepers::link`]'s (on no list) and
/// [`Sleepers::wake`]'s (just unlinked).
pub trait Sleepers {
    /// A record's name.
    type Id: Copy + Eq;
    /// The first record.
    fn first(&self) -> Option<Self::Id>;
    /// The record after `id`.
    fn next(&self, id: Self::Id) -> Option<Self::Id>;
    /// The record's thread and fenced VMO.
    fn sleeper(&self, id: Self::Id) -> (Tid, crate::aspace::VmoRef);
    /// Link `id`.
    fn link(&mut self, id: Self::Id);
    /// Unlink `id`.
    fn unlink(&mut self, id: Self::Id);
    /// Mark `id`, which was unlinked, woken: the last touch of the record.
    fn wake(&mut self, id: Self::Id);
    /// Did the record's join lend to the walker?
    fn lent(&self, id: Self::Id) -> bool;
    /// Record whether the join lent (the owner's, in the hold that linked it or the one it leaves in).
    fn set_lent(&mut self, id: Self::Id, on: bool);
}

/// How a join went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    /// The VMO's end counter moved since the call was refused (a hold of it ended), or the VMO went. Not linked.
    Ended,
    /// Nothing holds the VMO (the hold that refused the call ended, or none did). Not linked.
    NoWalk,
    /// Linked, asleep on the hold of this thread (to lend to, in the same hold); `None`: held by a thread that cannot be lent to (the idle hart's reclaim
    /// pass, which cannot be switched out and ends within its bound): the sleeper lends nothing and is woken at the end all the same.
    Joined(Option<Tid>),
}

/// Thread of record `id` joins the hold that refused its call when the VMO's end counter was `seen`, the VMO's counter being `now` and its holder `holder` (both read in
/// this hold of the family's lock: `Vmos::holder_view`; `None`: the VMO is gone, which is an end). `holder` is `None` when nothing holds the VMO, `Some(None)`
/// when something does that there is no thread to lend to.
pub fn join<S: Sleepers + ?Sized>(
    s: &mut S,
    id: S::Id,
    view: Option<(u64, Option<Option<Tid>>)>,
    seen: u64,
) -> Join {
    let Some((now, holder)) = view else {
        return Join::Ended;
    };
    if now != seen {
        return Join::Ended;
    }
    let Some(w) = holder else {
        return Join::NoWalk;
    };
    s.link(id);
    Join::Joined(w)
}

/// The hold over `vmos` has ended (its last section bumped the VMOs' end counters in an earlier hold of this lock): up to `out.len()` linked records whose VMO is
/// one of `vmos` leave the list, each marked woken last, and their threads are written to `out`. How many; the caller wakes them and calls again until a
/// call fills less than `out`.
pub fn collect<S: Sleepers + ?Sized>(
    s: &mut S,
    vmos: &[crate::aspace::VmoRef],
    out: &mut [Tid],
) -> usize {
    let mut n = 0usize;
    let mut cur = s.first();
    while let (Some(id), true) = (cur, n < out.len()) {
        cur = s.next(id);
        let (tid, vmo) = s.sleeper(id);
        if !vmos.contains(&vmo) {
            continue;
        }
        if let Some(slot) = out.get_mut(n) {
            *slot = tid;
        }
        s.unlink(id);
        s.wake(id);
        n = n.saturating_add(1);
    }
    n
}

/// The sleeper of record `id` leaves its wait, under the family's lock: unlinked if no end took it (`woken`, read in this hold). Whether it unlinked it.
pub fn leave<S: Sleepers + ?Sized>(s: &mut S, id: S::Id, woken: bool) -> bool {
    if woken {
        return false;
    }
    s.unlink(id);
    true
}

/// A `Vec` model of the list for the host tests: records made up front, the linked ones in their order.
#[derive(Debug, Default, Clone)]
pub struct VecSleepers {
    /// Every record ever made: `(tid, vmo, woken, lent)`.
    pub recs: alloc::vec::Vec<(Tid, crate::aspace::VmoRef, bool, bool)>,
    /// The linked records, in the order they linked.
    pub list: alloc::vec::Vec<usize>,
}

impl VecSleepers {
    /// A record for `tid`'s wait on VMO `vmo`, not linked: its index.
    pub fn make(&mut self, tid: Tid, vmo: crate::aspace::VmoRef) -> usize {
        self.recs.push((tid, vmo, false, false));
        self.recs.len().saturating_sub(1)
    }

    /// Is record `i` linked?
    pub fn linked(&self, i: usize) -> bool {
        self.list.contains(&i)
    }

    /// Was record `i` marked woken (and not reset since)?
    pub fn woken(&self, i: usize) -> bool {
        self.recs.get(i).is_some_and(|r| r.2)
    }

    /// A record about to join again: its mark cleared (a node is made anew for each join in the kernel).
    pub fn reset(&mut self, i: usize) {
        if let Some(r) = self.recs.get_mut(i) {
            r.2 = false;
        }
    }
}

impl Sleepers for VecSleepers {
    type Id = usize;
    fn first(&self) -> Option<usize> {
        self.list.first().copied()
    }
    fn next(&self, id: usize) -> Option<usize> {
        let at = self.list.iter().position(|&x| x == id)?;
        self.list.get(at.saturating_add(1)).copied()
    }
    fn sleeper(&self, id: usize) -> (Tid, crate::aspace::VmoRef) {
        self.recs
            .get(id)
            .map_or((0, crate::aspace::VmoRef::NONE), |r| (r.0, r.1))
    }
    fn link(&mut self, id: usize) {
        self.list.push(id);
    }
    fn unlink(&mut self, id: usize) {
        self.list.retain(|&x| x != id);
    }
    fn wake(&mut self, id: usize) {
        if let Some(r) = self.recs.get_mut(id) {
            r.2 = true;
        }
    }
    fn lent(&self, id: usize) -> bool {
        self.recs.get(id).is_some_and(|r| r.3)
    }
    fn set_lent(&mut self, id: usize, on: bool) {
        if let Some(r) = self.recs.get_mut(id) {
            r.3 = on;
        }
    }
}
