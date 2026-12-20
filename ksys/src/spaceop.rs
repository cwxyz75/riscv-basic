//! The threads a call in flight on an address space's ranges holds off (NR5, OD419): an unmap or a REPLACE (`kcore::aspace::AddressSpace::op_begin`) marks the
//! regions it works on with its token and records the thread that runs it. A call that meets such a region (an unmap, a protect or a REPLACE) is refused with
//! `Held(token)`, posts the need `SPACE_OP_PAGER`, and **sleeps until that call ends, lending it its effective priority**, as a thread a walk's fence holds off
//! sleeps for the walker (`crate::fence`, OD284); the kernel then makes the call again, so the caller never sees the refusal. The refused thread's wait is bounded by
//! the holder's call (KW1), which a kill of the holder ends too (the killed unmapper ends its operation first).
//!
//! **The list is the fence's** (`kcore::fence`, an intrusive list of nodes on the sleepers' stacks) headed in the operation's record in the space
//! (`AddressSpace::op_sleepers`), **under the space's `AS` lock** (no new lock). The node's VMO is `VmoRef::NONE`: the list is the operation's own, so no filtering by
//! VMO is needed. The join looks at the operation's holder in the same hold that links (`AddressSpace::op_holder` is `None` once the operation has ended, and the end
//! marks it in a hold of the same lock, before it collects), and the lend is made in that hold (`AS` comes before `PI`); the end collects 16 sleepers a hold, wakes them
//! with no lock held, and takes each lend back. Nothing is allocated and no list is scanned beyond the one operation's.
//!
//! The functions here are the fence's, named for the wait: the pure rules are `kcore::fence`'s, run over the operation's list (the kernel's
//! `klock::waitlist::WaitList`, the host model's `kcore::fence::VecSleepers`).

use kcore::donate::Graph;
use kcore::fence::Sleepers;
use kcore::sched::Tid;

pub use crate::fence::Entered;
pub use kcore::fence::BATCH;

/// Thread `me` (its node `id`) was refused for the range of the live operation whose holder is `holder` (`AddressSpace::op_holder`, read in this hold of the space's
/// lock; `None`: the operation has ended): it joins the operation's sleepers and lends its priority to the holder in the same hold. `Entered::NoWalk`: it has
/// ended, nothing is linked, the call is made again at once.
pub fn op_join<S: Sleepers + ?Sized, G: Graph>(
    s: &mut S,
    d: &G,
    (id, me): (S::Id, Tid),
    holder: Option<Tid>,
    sink: &mut dyn FnMut(kcore::donate::Change),
) -> Entered {
    crate::fence::fence_join(s, d, (id, me), Some((0, holder.map(Some))), 0, sink)
}

/// The sleepers of an operation that has ended: up to `out.len()` leave the list, each marked woken last, and their threads are written to `out`. How many; the
/// caller wakes them and calls again until a call fills less than `out`.
pub fn op_collect<S: Sleepers + ?Sized>(s: &mut S, out: &mut [Tid]) -> usize {
    kcore::fence::collect(s, &[kcore::aspace::VmoRef::NONE], out)
}

/// Thread `me` leaves its wait (killed or interrupted, or after an end woke it: `woken`, read in this hold): off the list if no end took it off, its lend revoked.
pub fn op_leave<S: Sleepers + ?Sized, G: Graph>(
    s: &mut S,
    d: &G,
    (id, me): (S::Id, Tid),
    woken: bool,
    sink: &mut dyn FnMut(kcore::donate::Change),
) -> bool {
    crate::fence::fence_leave(s, d, (id, me), woken, sink)
}

/// A sleeper's own take-back of its lend as it leaves, after an end took its node off.
pub use crate::fence::fence_take_back as op_take_back;
/// The end takes back the lend thread `t` made to the holder `holder`.
pub use crate::fence::fence_unlend as op_unlend;

/// How a held-off call's wait ended (NR5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waited {
    /// The holder's call has ended (or the target is gone, or the operation was never there): make the call again.
    Remake,
    /// An interrupt ended the wait (`thread_interrupt`): the call answers INTERRUPTED, having changed nothing.
    Interrupted,
    /// The thread was killed: it gives up, and the kill ends it on its way out.
    Killed,
    /// The holder is the waiting thread itself (NR6): a REPLACE's runner makes no access of its own to the range it holds, so this is never reached; if it were, a
    /// sleep for its own end would never end, so the access fails instead (a fault is the program's, a call answers BAD_STATE).
    Own,
}

/// What a sleeper does when it leaves its wait: a kill gives up; an end that woke it (`woken`) makes the call again whether or not an interrupt is also pending (the
/// interrupt stays for the next wait); otherwise an interrupt that is pending (`take_interrupt` takes it) answers INTERRUPTED, and nothing pending is a spurious wake, so
/// the call is made again.
pub fn settle(killed: bool, woken: bool, take_interrupt: impl FnOnce() -> bool) -> Waited {
    if killed {
        Waited::Killed
    } else if !woken && take_interrupt() {
        Waited::Interrupted
    } else {
        Waited::Remake
    }
}
