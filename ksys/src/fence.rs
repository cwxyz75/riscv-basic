//! The threads a walk over a VMO's mappings holds off (T335 slice C, OD283, OD284), as the donation graph sees them: a thread whose access met the fence
//! (`kcore::aspace::FaultError::Fenced`) sleeps until the walk ends **lending its effective priority to the walker** (the thread that runs the walk,
//! named by the fence's need), as a PI futex's waiter lends to the owner and a `channel_call` caller to its server (SCHED-SMP-SPEC 4.8): a walker of
//! low priority that a busier thread would keep off its hart runs at the priority of the best thread it holds off. No table and no cap: the
//! sleepers are the walker's donors (the graph's intrusive in-edge list) whose record says they wait on its walk (`UThread::fence`); the walk's end
//! takes them off and wakes them (`fence_wake`). Pure: the kernel holds the object lock and the graph's, and applies the priority changes (`sink`).

use crate::state::Threads;
use kcore::donate::{Change, Changes, Donations};
use kcore::sched::Tid;

/// Thread `me` is held off by the walk `walker` runs: it is marked as asleep on that walk and lends its effective priority to the walker. A refused
/// lend (the walker is gone from the graph, or the chain would be too long or close a cycle) leaves the mark: the thread is still woken at the walk's
/// end. Whether it lends.
pub fn fence_enter(
    threads: &mut Threads,
    d: &mut Donations,
    (me, walker): (Tid, Tid),
    sink: &mut dyn FnMut(&[Change]),
) -> bool {
    let Some(t) = threads.get_mut(&me) else {
        return false;
    };
    t.fence = Some(walker);
    t.fence_woken = false;
    let mut ch = Changes::default();
    // (a thread held off is blocked on the walk, as a lock's waiter on its owner: no other lend of its own can be in place, DN3)
    let lent = walker != me && d.donate_into(me, walker, &mut ch).is_ok();
    sink(ch.as_slice());
    lent
}

/// Is thread `me` still asleep on a walk (not yet woken by its end)?
pub fn is_fenced(threads: &Threads, me: Tid) -> bool {
    threads
        .get(&me)
        .is_some_and(|t| t.fence.is_some() && !t.fence_woken)
}

/// Thread `me` leaves its wait (woken, killed): its mark and its lend go (nothing if the walk's end took them already).
pub fn fence_leave(
    threads: &mut Threads,
    d: &mut Donations,
    me: Tid,
    sink: &mut dyn FnMut(&[Change]),
) {
    let Some(t) = threads.get_mut(&me) else {
        return;
    };
    t.fence_woken = false;
    let Some(walker) = t.fence.take() else {
        return;
    };
    if d.target(me) == Some(walker) {
        let mut ch = Changes::default();
        d.revoke_into(me, &mut ch);
        sink(ch.as_slice());
    }
}

/// The walk `walker` ran has ended: up to `out.len()` of the threads asleep on it (the walker's donors whose mark names it and that are not woken yet)
/// are marked woken and written to `out` for the kernel to wake. Each keeps its lend until it leaves its wait (`fence_leave`, which it makes as it
/// runs again): the walker keeps the priority it was lent through the tail of its own call. How many; the kernel calls again until none is left.
pub fn fence_wake(
    threads: &mut Threads,
    d: &mut Donations,
    walker: Tid,
    out: &mut [Tid],
    sink: &mut dyn FnMut(&[Change]),
) -> usize {
    let mut n = 0usize;
    let _ = sink;
    for t in d.donors(walker) {
        let Some(slot) = out.get_mut(n) else {
            break;
        };
        if threads
            .get(&t)
            .is_some_and(|r| r.fence == Some(walker) && !r.fence_woken)
        {
            *slot = t;
            n = n.saturating_add(1);
        }
    }
    for &t in out.iter().take(n) {
        if let Some(r) = threads.get_mut(&t) {
            r.fence_woken = true;
        }
    }
    n
}
