//! Threads a hold on a VMO keeps off (T335 slice C, OD283, OD284: `FaultError::Fenced`; NR2, OD419), with **no `OBJ0`** (OMM2). A hold is a walk over the VMO's
//! mappings (a SNAPSHOT's, a `pager_supply`'s, a writeback's, a seal's) or a chunked range call (a `vmo_decommit`, a `vmo_set_size`, a memory-pressure drop):
//! **one holder at a time** in the VMO's record. What it keeps off: a write fault on a page a SNAPSHOT's source or child does not own while its walk runs, any
//! access to the source of a `pager_supply` under way, a kernel copy or a call on such a page, and a call that would race a range call's cursor (a second
//! decommit, a resize, a child, a supply, a seal, a stranger's mapping). Such a thread **sleeps until the hold ends, lending its effective priority to the
//! holder** (the thread that runs the hold, kept in the held VMO's record by the section that put the hold up, `Vmos::holder_view`; none for the idle hart's
//! reclaim pass, which cannot be switched out) through the donation graph, as a PI futex's waiter lends to the owner (`ksys::fence`): a holder of low priority
//! that a busier thread would keep off its hart runs at the priority of the best thread it holds off, so the wait is bounded by the hold (KW1), not by the busy
//! thread. (A hold's own length is the work it does, and for a supply waiting for its destination's holder, the holders' calls in turn: each round is a whole bounded call, NR3.) The kernel then makes the call again (`trap::fence_restart`), so the caller never sees the refusal.
//!
//! **Everything is in the fenced VMO's family, under its `VMO` lock** (no new lock): the walker, and the list of sleepers (`kcore::fence`, nodes on the
//! sleepers' own stacks, `klock::waitlist::WaitList<FenceSleeper>`, headed in the family's cell: `vmofam::Session::fence_sleepers`), beside the holder and the VMO's own end
//! counter (`Vmo::ended`, NR2: no global atomic) that the hold's last section bumps.
//! The join looks at the VMO's counter and its holder and links in one hold of that lock, so a sleeper either joins before the bump's hold (and the end's
//! collection, a later hold, finds it) or sees the counter moved (P8). The lend is made in the same hold (`VMO` comes before `PI`). The sleep is the
//! prepare-first one (`thread::wait_prepared`), on the node's woken mark and the process's end word, atomics both. A sleeper holds a pin on the family's
//! cell from its join to its leave, so the cell its node is in is not freed while the node may be linked. No table, no cap and no timed look.

use super::*;
use core::sync::atomic::{AtomicU64, Ordering};
use kcore::fence::{FenceSleeper, BATCH};
use klock::waitlist::WaitList;

/// The fence sleepers linked in every family now (`debug_stat` 373): up at each join, down at each unlink (an end's or a leave's). 0 at rest.
pub(crate) static FENCE_LINKED: AtomicU64 = AtomicU64::new(0);
/// The joins since boot (`debug_stat` 374): the suite's positive control that a thread was held off.
pub(crate) static FENCE_JOINS: AtomicU64 = AtomicU64::new(0);

/// Sleep until the hold on the VMO the fence's need names has ended (`need.vmo` the held VMO, `need.page` the value of its end counter when the access or call
/// was refused), lending the holder this thread's priority, or until the thread is killed. An interrupt does not end it (the hold is bounded). Whether the hold
/// ended (false: the thread was killed, and the caller gives up). The wait holds no lock.
#[inline(never)]
pub(super) fn wait(need: kcore::aspace::PagerNeed) -> bool {
    wait_for(need, true)
}

/// [`wait`] for a thread that is itself a holder (a `pager_supply` waiting for the holder of its destination, NR3, with its source's mark up): **a kill ends it, a
/// suspension does not stop it here** (the stop would keep the source's mark up, and everything fenced on the source off, for as long as the suspension lasts; it
/// takes effect when the thread returns to user mode, as for any walker). Whether the hold ended (false: killed).
#[inline(never)]
pub(super) fn wait_holding(need: kcore::aspace::PagerNeed) -> bool {
    wait_for_as(need, true, false)
}

/// [`wait`] for a read request's step (AVR2): **a kill does not end it** (KERNEL-V1-SPEC's second amendment, item 8: a request is never ended by an interruption; the request is
/// another process's, and its step is run by whichever thread ended the wait). The walk is bounded (KW1), so the wait is; the thread, killed or not, leaves it when the walk has ended.
#[inline(never)]
pub(super) fn wait_for_the_walk(need: kcore::aspace::PagerNeed) {
    let _ = wait_for(need, false);
}

/// The wait of [`wait`]; `killable`: a kill of the thread ends it (false returned).
#[inline(never)]
fn wait_for(need: kcore::aspace::PagerNeed, killable: bool) -> bool {
    wait_for_as(need, killable, killable)
}

/// [`wait_for`]; `stops`: a suspension of the thread stops it in the wait.
#[inline(never)]
fn wait_for_as(need: kcore::aspace::PagerNeed, killable: bool, stops: bool) -> bool {
    let me = thread::current();
    let (vmo, seen) = (need.vmo, need.page);
    let aspace = own_pid().and_then(proc_space);
    loop {
        if killable && super::lifecycle::killed_now().is_some() {
            return false;
        }
        // (no family has the VMO's tag: the VMO went with its family, and no walk fences it)
        let Some(pin) = crate::vmofam::FamPin::of(vmo) else {
            return true;
        };
        let node = FenceSleeper::new(me, vmo);
        match join(&pin, &node, seen) {
            ksys::fence::Entered::Ended | ksys::fence::Entered::NoWalk => return true,
            ksys::fence::Entered::Lent => {}
            ksys::fence::Entered::Unlent => {
                // (SCHED-SMP-SPEC 4.8's diagnostic: a lend the graph refused; the thread is still woken at the walk's end)
                thread::DONATIONS_REFUSED.fetch_add(1, Ordering::Relaxed);
            }
        }
        let ready = || {
            node.is_woken() || (killable && aspace.as_ref().is_some_and(|a| a.ending() & 1 != 0))
        };
        if stops {
            thread::wait_prepared(ready, || thread::Registered::Yes, u64::MAX);
        } else {
            // (a request's step stops for nothing: a `thread_suspend` of the stepper would hold another process's request)
            thread::wait_unstopping(ready, || thread::Registered::Yes, u64::MAX);
        }
        // (woken by the walk's end, or killed: the thread leaves the walk, and its lend goes if the end has not taken it back already)
        leave(&pin, &node);
        drop(pin);
        if killable && super::lifecycle::killed_now().is_some() {
            return false;
        }
        // (the end that woke it moved the VMO's counter: the next join says so in its hold, and the call is made again. A wake of an earlier hold's end, in the tail
        // of a second hold, finds the counter where it was and sleeps again)
    }
}

/// The look and the join, in one hold of the family's lock (the hold's last section bumps the VMO's end counter in a hold of it, and its end collects the
/// sleepers in a later one), and the lend to the walker in the same hold. A frame of its own (KT13).
#[inline(never)]
fn join(pin: &crate::vmofam::FamPin, node: &FenceSleeper, seen: u64) -> ksys::fence::Entered {
    let mut mem = crate::vmofam::Session::local();
    let _ = mem.fam_pinned(pin);
    let entered = mem.fence_sleepers(|vmos, l| {
        let view = vmos.holder_view(node.vmo());
        let id = WaitList::id_of(node);
        let me = node.tid();
        let entered = irq::off(|| {
            thread::pi_op(|d, sink| ksys::fence::fence_join(l, d, (id, me), view, seen, sink))
        });
        if matches!(
            entered,
            ksys::fence::Entered::Lent | ksys::fence::Entered::Unlent
        ) {
            // (counted in the hold that linked it: the end's count down is in a later hold)
            FENCE_LINKED.fetch_add(1, Ordering::Relaxed);
            FENCE_JOINS.fetch_add(1, Ordering::Relaxed);
        }
        entered
    });
    mem.end();
    entered
}

/// The sleeper leaves its wait: a node an end took off is its own already, and only its lend is taken back (no lock but the graph's); one still linked
/// (a kill woke it) is taken off under the family's lock, and its lend with it. A frame of its own (KT13).
#[inline(never)]
fn leave(pin: &crate::vmofam::FamPin, node: &FenceSleeper) {
    let me = node.tid();
    if node.is_woken() {
        if node.lent() {
            node.set_lent(false);
            irq::off(|| thread::pi_op(|d, sink| ksys::fence::fence_take_back(d, me, sink)));
        }
        return;
    }
    let mut mem = crate::vmofam::Session::local();
    let _ = mem.fam_pinned(pin);
    mem.fence_sleepers(|_, l| {
        let id = WaitList::id_of(node);
        // (read under the lock: an end that took the node off since the look above marked it in a hold of this same lock)
        let woken = node.is_woken();
        let unlinked = irq::off(|| {
            thread::pi_op(|d, sink| ksys::fence::fence_leave(l, d, (id, me), woken, sink))
        });
        if unlinked {
            FENCE_LINKED.fetch_sub(1, Ordering::Relaxed);
        }
    });
    mem.end();
}

/// The walk (or any hold: NR2) the calling thread ran over the VMOs `vmos` has ended (after its last section, with no lock held): its sleepers are taken off their family's
/// list, 16 at a time, woken, and then their lends to this thread taken back with no lock held but the graph's (so that this thread, back at its own
/// priority, is not preempted holding the family's lock the woken threads need); then the VMOs' walker goes, where it is still this thread.
pub(super) fn ended(vmos: &[kcore::aspace::VmoRef]) {
    ended_hold(vmos, true);
}

/// A range call's (or a reclaim drop's) hold on the VMO has ended: as `ended`, but with no walker to clear (`range_end` set the whole holder to none in the hold that
/// bumped the counter), so the second hold of the family `clear_walkers` takes is not paid by every decommit and drop (NR2).
pub(super) fn ended_range(vmos: &[kcore::aspace::VmoRef]) {
    ended_hold(vmos, false);
}

fn ended_hold(vmos: &[kcore::aspace::VmoRef], walk: bool) {
    let walker = thread::current();
    loop {
        let mut batch = [0u64; BATCH];
        let n = collect_pass(vmos, &mut batch);
        let Some(w) = batch.get(..n).filter(|w| !w.is_empty()) else {
            break;
        };
        wake_and_unlend(w, walker);
        // (one drain: a pass short of a full batch saw the lists without a sleeper of these VMOs, and no thread joins this walk after its end's bump. A
        // thread on a list now joined a second walk of the VMO that put its fence up since: that walk's end wakes it)
        if n < batch.len() {
            break;
        }
    }
    if walk {
        clear_walkers(vmos, walker);
    }
}

/// One pass of the end: up to `batch.len()` sleepers of `vmos` taken off their family's list (one section of the family). How many. A frame of its own
/// (KT13).
#[inline(never)]
fn collect_pass(vmos: &[kcore::aspace::VmoRef], batch: &mut [u64]) -> usize {
    let mut mem = crate::vmofam::Session::local();
    let mut n = 0usize;
    // (a SNAPSHOT's source and child are one family: the second look is the same section, and finds what the first left, if its batch filled)
    for &v in vmos {
        // (family-level: the sleepers linked under a VMO that has since gone are still on the family's list, `ksys::fence::collect_family`)
        let _ = ksys::fence::collect_family(&mut mem, v);
        let rest = batch.get_mut(n..).unwrap_or(&mut []);
        let got = mem.fence_sleepers(|_, l| {
            let got = kcore::fence::collect(l, vmos, rest);
            // (counted down in the hold that unlinked them)
            FENCE_LINKED.fetch_sub(got as u64, Ordering::Relaxed);
            got
        });
        n = n.saturating_add(got);
    }
    mem.end();
    n
}

/// The sleepers `w` collected are woken, then their lends to `walker` taken back, with no lock but the graph's. A frame of its own (KT13).
#[inline(never)]
fn wake_and_unlend(w: &[u64], walker: u64) {
    super::wake::wake_ids(w);
    irq::off(|| {
        thread::pi_op(|d, sink| {
            for &t in w {
                ksys::fence::fence_unlend(d, t, walker, sink);
            }
        })
    });
}

/// The walk's VMOs lose their walker, where it is still `walker` (a later walk's is left). A frame of its own (KT13).
#[inline(never)]
fn clear_walkers(vmos: &[kcore::aspace::VmoRef], walker: u64) {
    let mut mem = crate::vmofam::Session::local();
    for &v in vmos {
        mem.fam(v).vmos.clear_walker(v, walker);
    }
    mem.end();
}
