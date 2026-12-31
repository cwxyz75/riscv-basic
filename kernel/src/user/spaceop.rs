//! Threads a call in flight on an address space's ranges holds off (NR5, NR6, OD419): an unmap, a protect, a map, a clone or a REPLACE refused for a range an unmap or a REPLACE holds or reserves, a page fault on such a range, and a copy of the kernel that meets one
//! (`kcore::aspace::AddressSpace::op_begin`, the region's `held` token) sleeps **until that call ends, lending its effective priority to the thread that runs it**,
//! and the kernel makes the call again (`trap::need_restart`), so the caller never sees the refusal. The model is the walk's fence (`super::fence`): the wait is bounded by
//! the holder's call (KW1), and it ends with the holder's end, the holder's kill (the killed unmapper ends its operation first), the target's teardown, a kill or an
//! interrupt of the sleeper.
//!
//! **Everything is in the target space, under its `AS` lock** (no new lock): the holder (`AddressSpace::op_holder`) and the operation's list of sleepers
//! (`op_sleepers`, nodes on the sleepers' own stacks: `kcore::fence::FenceSleeper`, `klock::waitlist::WaitList`, with the node's VMO `VmoRef::NONE`: the list is the
//! operation's own). The join reads the holder and links in one hold, and makes the lend in that hold (`AS` comes before `PI`); the end marks the operation ended in a
//! hold (after which a join finds no holder and links nothing: a sleeper either joins before that hold, and the end's collection, a later hold, finds it, or it sees
//! the operation ended) and then collects the sleepers 16 a hold, waking them with no lock held. A sleeper holds a share of the target's cell from its join to its
//! leave (`proc_space`): the cell its node is in is not vacated while the node may be linked, and the target's teardown ends every operation of the space and wakes
//! what each holds off (`abandon_all`) before it waits for the shares. No table, no cap, no timed look.

use super::*;
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
use core::sync::atomic::{AtomicU64, Ordering};
use kcore::fence::{FenceSleeper, BATCH};
use klock::waitlist::WaitList;

/// The sleepers linked on an operation's list now, in every space (`debug_stat` 420): up at each join, down at each unlink. 0 at rest.
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub(crate) static SPACEOP_LINKED: AtomicU64 = AtomicU64::new(0);
/// The joins since boot (`debug_stat` 421): the suite's positive control that a call was held off.
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub(crate) static SPACEOP_ADOPTED: AtomicU64 = AtomicU64::new(0);
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub(crate) static SPACEOP_JOINS: AtomicU64 = AtomicU64::new(0);
/// The REPLACE calls that have run since boot and the clearing passes they made (`debug_stat` 429 and 430): equal while no pass ever starts again (NR6).
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub(crate) static REPLACE_CALLS: AtomicU64 = AtomicU64::new(0);
#[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
pub(crate) static REPLACE_PASSES: AtomicU64 = AtomicU64::new(0);

/// The suite's pause hooks (test kernels and the release-suite kernel only; the others compile them out): a thread armed for a hook stops at the hook's point in its next
/// call, says so (a count the test reads), and sleeps in 1 ms naps until the test releases it or it is killed. Not a wait of the system: a hook that makes an order certain
/// where a timed guess made it probable (an earlier version of the tests made the kill or the lend land by delays, and failed on a loaded host).
#[cfg_attr(
    all(feature = "release", not(feature = "release-suite")),
    allow(dead_code)
)]
pub(super) struct PauseHook {
    /// The thread (its id plus one) whose next call pauses, `u64::MAX` for any thread's (a child process has no debug resource of its own), 0 for none.
    who: core::sync::atomic::AtomicU64,
    paused: core::sync::atomic::AtomicU64,
    go: core::sync::atomic::AtomicU64,
}

/// A range call's pause (`debug_stat` 431 to 434): an unmap's after its begin (the regions marked dying, no step made), a REPLACE's after its first clearing step (the range
/// reserved and its first page cleared).
pub(super) static OPS_PAUSE: PauseHook = PauseHook::new();
/// (A pause is a 1 ms poll, which CONCURRENCY rule 2 forbids in the system: this is compiled out of the production kernel, as the supply hook is.)
/// A walk's pause (`debug_stat` 435 to 437): the start of a walk the thread runs with the VMO's mark up (a writeback's), so that the thread is the holder of the VMO until released.
pub(super) static WALK_PAUSE: PauseHook = PauseHook::new();

impl PauseHook {
    const fn new() -> Self {
        PauseHook {
            who: core::sync::atomic::AtomicU64::new(0),
            paused: core::sync::atomic::AtomicU64::new(0),
            go: core::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Arm the hook for the calling thread (`any`: for whichever thread reaches it first).
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    fn arm(&self, any: bool) {
        self.go.store(0, Ordering::SeqCst);
        let who = if any {
            u64::MAX
        } else {
            (thread::current() as u64).wrapping_add(1)
        };
        self.who.store(who, Ordering::SeqCst);
    }

    /// Let the paused thread go, and take down an arming that no thread has reached (the next call is not stopped by it).
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    fn release(&self) {
        self.who.store(0, Ordering::SeqCst);
        self.go.store(1, Ordering::SeqCst);
    }

    /// The hook's point: a thread it is armed for stops here until released or killed.
    #[inline(always)]
    pub(super) fn point(&self) {
        #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
        {
            let who = self.who.load(Ordering::SeqCst);
            if who == 0 || (who != u64::MAX && who != (thread::current() as u64).wrapping_add(1)) {
                return;
            }
            // (one thread takes the arming: the swap)
            if self
                .who
                .compare_exchange(who, 0, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }
            self.paused.fetch_add(1, Ordering::SeqCst);
            // (asleep in 1 ms naps, not spinning: the suite runs busy threads beside it, and a test hook is no reason to hold a hart)
            while self.go.swap(0, Ordering::SeqCst) == 0 && super::lifecycle::killed_now().is_none()
            {
                // (a test's hook: the call keeps what it holds, as a preempted one would)
                thread::bounded_sleep(|| {
                    thread::wait_unstopping(
                        || self.go.load(Ordering::SeqCst) != 0,
                        || thread::Registered::Yes,
                        thread::now_ns().saturating_add(1_000_000),
                    )
                });
            }
        }
    }
}

/// `debug_stat` 431 to 437: 431 arms the calling thread's next range call at `OPS_PAUSE` (0 returned), 432 any thread's, 433 reads the count of calls paused there, 434
/// releases the paused one; 435 arms the calling thread's next walk at `WALK_PAUSE`, 436 reads the count paused, 437 releases it. The production kernel answers 0.
pub(super) fn pause_stat(which: u64) -> u64 {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    {
        match which {
            431 => OPS_PAUSE.arm(false),
            432 => OPS_PAUSE.arm(true),
            433 => return OPS_PAUSE.paused.load(Ordering::SeqCst),
            434 => OPS_PAUSE.release(),
            435 => WALK_PAUSE.arm(false),
            436 => return WALK_PAUSE.paused.load(Ordering::SeqCst),
            _ => WALK_PAUSE.release(),
        }
        0
    }
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    {
        let _ = which;
        0
    }
}

pub(super) use ksys::spaceop::Waited;

/// Sleep until the call of operation `token` on process `pid`'s space has ended, lending it this thread's priority. The wait holds no lock. `interruptible`: an interrupt
/// of the thread ends it (`Waited::Interrupted`, the interrupt taken) as for a call that has done nothing yet; a fault (NR6) is not, and leaves the interrupt pending.
#[inline(never)]
pub(super) fn wait(pid: u64, token: u32, interruptible: bool) -> Waited {
    if super::lifecycle::killed_now().is_some() {
        return Waited::Killed;
    }
    // (no space: the process is gone or going; the remade call answers what a call on one answers)
    let Some(cell) = proc_space(pid) else {
        return Waited::Remake;
    };
    let own = own_pid().and_then(proc_space);
    let node = FenceSleeper::new(thread::current(), kcore::aspace::VmoRef::NONE);
    let Some(entered) = join(&cell, &node, token) else {
        return Waited::Own;
    };
    match entered {
        ksys::spaceop::Entered::Ended | ksys::spaceop::Entered::NoWalk => {
            // (an operation that has ended but is not released yet, which an unmap out of memory may name: a preemption point, so its ender runs)
            // (`slice_point`: on a page fault's path that is a switch point, never a window, X7)
            super::calls::slice_point();
            return Waited::Remake;
        }
        ksys::spaceop::Entered::Lent => {}
        ksys::spaceop::Entered::Unlent => {
            // (SCHED-SMP-SPEC 4.8's diagnostic: a lend the graph refused; the thread is still woken at the holder's end)
            thread::DONATIONS_REFUSED.fetch_add(1, Ordering::Relaxed);
        }
    }
    let ready = || {
        node.is_woken()
            || own.as_ref().is_some_and(|a| a.ending() & 1 != 0)
            || (interruptible && thread::interrupt_pending_own())
    };
    thread::wait_prepared(ready, || thread::Registered::Yes, u64::MAX);
    // (woken by the end, killed or interrupted: the thread leaves the list if the end has not taken it off, and its lend goes if the end has not taken it back)
    leave(&cell, &node, token);
    let woken = node.is_woken();
    drop(cell);
    ksys::spaceop::settle(super::lifecycle::killed_now().is_some(), woken, || {
        interruptible && super::lifecycle::take_interrupt()
    })
}

/// The look at the holder and the join, in one hold of the target's `AS` lock, and the lend in the same hold. A frame of its own (KT13).
#[inline(never)]
fn join(
    cell: &alloc::sync::Arc<klock::aslock::AsCell>,
    node: &FenceSleeper,
    token: u32,
) -> Option<ksys::spaceop::Entered> {
    let mut space = cell.lock();
    let holder = space.op_holder(token);
    // (a thread waits for a call that another thread runs: a REPLACE's runner makes no access of its own to the range it holds, NR6; `None`: it would sleep for itself)
    if holder == Some(node.tid()) {
        debug_assert!(false, "a thread waits for its own call");
        return None;
    }
    let Some(head) = space.op_sleepers(token) else {
        return Some(ksys::spaceop::Entered::NoWalk);
    };
    // SAFETY: the target's `AS` lock is held (`space`) for the length of the list, and every node linked through the head is a sleeper's on its own stack, which stays
    // until its owner unlinks it under this lock or sees it woken (`leave`; the module's contract, `klock::waitlist`).
    let mut l = unsafe { WaitList::<FenceSleeper>::new(head) };
    let id = WaitList::id_of(node);
    let me = node.tid();
    let entered = irq::off(|| {
        thread::pi_op(|d, sink| ksys::spaceop::op_join(&mut l, d, (id, me), holder, sink))
    });
    if matches!(
        entered,
        ksys::spaceop::Entered::Lent | ksys::spaceop::Entered::Unlent
    ) {
        // (counted in the hold that linked it: the end's count down is in a later hold)
        count_join();
    }
    Some(entered)
}

/// The sleeper leaves its wait: a node an end took off is its own already, and only its lend is taken back (no lock but the graph's); one still linked (a kill or
/// an interrupt woke it) is taken off under the target's `AS` lock, and its lend with it. A frame of its own (KT13).
#[inline(never)]
fn leave(cell: &alloc::sync::Arc<klock::aslock::AsCell>, node: &FenceSleeper, token: u32) {
    let me = node.tid();
    if node.is_woken() {
        if node.lent() {
            node.set_lent(false);
            irq::off(|| thread::pi_op(|d, sink| ksys::spaceop::op_take_back(d, me, sink)));
        }
        return;
    }
    let mut space = cell.lock();
    // (read under the lock: an end that took the node off since the look above marked it in a hold of this same lock)
    let woken = node.is_woken();
    let Some(head) = space.op_sleepers(token) else {
        debug_assert!(woken, "an operation went with a sleeper linked");
        // (the target's teardown took the node off and let the operation go, with no holder to take the lend back from: the sleeper takes its own back)
        drop(space);
        if node.lent() {
            node.set_lent(false);
            irq::off(|| thread::pi_op(|d, sink| ksys::spaceop::op_take_back(d, me, sink)));
        }
        return;
    };
    // SAFETY: as in `join`.
    let mut l = unsafe { WaitList::<FenceSleeper>::new(head) };
    let id = WaitList::id_of(node);
    let unlinked = irq::off(|| {
        thread::pi_op(|d, sink| ksys::spaceop::op_leave(&mut l, d, (id, me), woken, sink))
    });
    if unlinked {
        count_unlinked(1);
    }
}

/// The call that ran operation `token` on process `tpid`'s space has ended (its steps are done or stopped, its swap or abort has run, or its caller was killed):
/// the operation is marked ended in a hold of the space, so that a call refused for its regions after that finds them orphans or gone and joins no list; then its
/// sleepers are taken off, 16 a hold, woken with no lock held, and their lends to this thread taken back, with a preemption point between two batches; the
/// operation's record goes with the last. A target that is gone has no operation left: its teardown ended them all. Called with no lock held.
pub(super) fn ended(tpid: u64, token: u32) {
    let Some(cell) = proc_space(tpid) else {
        return;
    };
    let holder = thread::current();
    cell.lock().op_end(token);
    loop {
        let mut batch = [0u64; BATCH];
        let (n, done) = collect_pass(&cell, token, &mut batch);
        if let Some(w) = batch.get(..n).filter(|w| !w.is_empty()) {
            wake_and_unlend(w, Some(holder));
        }
        if done {
            break;
        }
        irq::window();
    }
}

/// One pass of an end: up to `batch.len()` sleepers of operation `token` taken off its list (one hold of the space), and the record dropped when the list is empty.
/// How many, and whether the operation is gone. A frame of its own (KT13).
#[inline(never)]
fn collect_pass(
    cell: &alloc::sync::Arc<klock::aslock::AsCell>,
    token: u32,
    batch: &mut [u64],
) -> (usize, bool) {
    let mut space = cell.lock();
    let n = match space.op_sleepers(token) {
        None => return (0, true),
        Some(head) => {
            // SAFETY: as in `join`.
            let mut l = unsafe { WaitList::<FenceSleeper>::new(head) };
            let got = ksys::spaceop::op_collect(&mut l, batch);
            // (counted down in the hold that unlinked them)
            count_unlinked(got as u64);
            got
        }
    };
    let gone = space.op_release(token);
    (n, gone)
}

/// The sleepers `w` collected are woken, then their lends to `holder` (the thread that ran the operation, if it is still to take them back) revoked, with no lock but the
/// graph's. A frame of its own (KT13).
#[inline(never)]
fn wake_and_unlend(w: &[u64], holder: Option<u64>) {
    super::wake::wake_ids(w);
    if let Some(holder) = holder {
        irq::off(|| {
            thread::pi_op(|d, sink| {
                for &t in w {
                    ksys::spaceop::op_unlend(d, t, holder, sink);
                }
            })
        });
    }
}

/// The teardown of a process's space, before it waits for the shares of its cell (`lifecycle::teardown_memory`): every operation the space still has ends, and each
/// one's sleepers are woken, so that none holds a share of the cell for ever (the holder that would have ended it is a thread of another process that gave up, or
/// was killed with its call unmade). No new join is possible: the process is out of the table, so `proc_space` finds nothing. The lends the sleepers made are taken
/// back by the sleepers themselves as they leave. Called with no lock held.
pub(super) fn abandon_all(cell: &alloc::sync::Arc<klock::aslock::AsCell>) {
    loop {
        let Some(token) = cell.lock().op_first() else {
            break;
        };
        cell.lock().op_end(token);
        loop {
            let mut batch = [0u64; BATCH];
            let (n, done) = collect_pass(cell, token, &mut batch);
            if let Some(w) = batch.get(..n).filter(|w| !w.is_empty()) {
                wake_and_unlend(w, None);
            }
            if done {
                break;
            }
            irq::window();
        }
    }
}

/// The suite's positive controls (`debug_stat` 420 and 421): test kernels only, so the production kernel has no global counter on the held-off path (CONCURRENCY).
#[inline(always)]
fn count_join() {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    {
        SPACEOP_LINKED.fetch_add(1, Ordering::Relaxed);
        SPACEOP_JOINS.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline(always)]
fn count_unlinked(_n: u64) {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    SPACEOP_LINKED.fetch_sub(_n, Ordering::Relaxed);
}

/// A REPLACE adopted `n` dying regions of a killed unmapper (`debug_stat` 422).
#[inline(always)]
pub(super) fn count_adopted(_n: u32) {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    SPACEOP_ADOPTED.fetch_add(u64::from(_n), Ordering::Relaxed);
}

/// A REPLACE call ended having made `passes` clearing passes (`debug_stat` 429 and 430; test kernels only).
#[inline(always)]
pub(super) fn count_replace(_passes: u32) {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    {
        // (a call that took no step, its target ended first, made no pass and is not counted: 429 and 430 differ only if a pass was started again)
        if _passes == 0 {
            return;
        }
        REPLACE_CALLS.fetch_add(1, Ordering::Relaxed);
        REPLACE_PASSES.fetch_add(u64::from(_passes), Ordering::Relaxed);
    }
}

/// The counters for `debug_stat` 420, 421, 422, 429 and 430 (0 in the production kernel).
pub(super) fn stat(which: u64) -> u64 {
    #[cfg(not(all(feature = "release", not(feature = "release-suite"))))]
    {
        match which {
            420 => SPACEOP_LINKED.load(Ordering::Relaxed),
            421 => SPACEOP_JOINS.load(Ordering::Relaxed),
            429 => REPLACE_CALLS.load(Ordering::Relaxed),
            430 => REPLACE_PASSES.load(Ordering::Relaxed),
            _ => SPACEOP_ADOPTED.load(Ordering::Relaxed),
        }
    }
    #[cfg(all(feature = "release", not(feature = "release-suite")))]
    {
        let _ = which;
        0
    }
}
