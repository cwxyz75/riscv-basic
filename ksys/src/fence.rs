//! The threads a walk over a VMO's mappings holds off (T335 slice C, OD283, OD284; OMM2): a thread whose access met the fence (`FaultError::Fenced`),
//! or whose call a walk refused, sleeps until the walk ends **lending its effective priority to the walker** (the thread that runs the walk) through the
//! donation graph, as a PI futex's waiter lends to the owner and a `channel_call` caller to its server (SCHED-SMP-SPEC 4.8): a walker of low priority
//! that a busier thread would keep off its hart runs at the priority of the best thread it holds off.
//!
//! **No table and no cap.** The sleepers are an intrusive list of nodes on their own stacks in the fenced VMO's family (`kcore::fence`), and the
//! walker is in the VMO's record (`Vmos::walker`), both under the family's `VMO` lock: joining, leaving and waking allocate nothing and cost what they
//! touch. A thread whose lend the graph refuses (a chain of lends into it already as long as the graph allows) is on the list all the same, and is
//! woken with the rest. Pure: the kernel holds the family's lock, makes the edges in the graph (`sink` applies the priority changes) and wakes by id.

use kcore::donate::{self, Change, Graph, Kind};
use kcore::fence::{Join, Sleepers};
use kcore::sched::Tid;

/// The section in which a walk's end collects the sleepers linked under VMO `v` (and the family's other VMOs): **family-level work, opened by the tag**
/// (`MemAccess::family_of`) and not by the VMO. The sleepers linked under a VMO that has since gone (or whose place was made again) are still on the
/// family's list, and the walk's end must wake them: a `fam(v)` for a VMO that went is the void, whose list is empty, and they would sleep for good
/// (VID1 review).
pub fn collect_family<M: kcore::pagetable::PhysMem>(
    mem: &mut dyn kcore::vmofam::MemAccess<M>,
    v: kcore::aspace::VmoRef,
) -> kcore::vmofam::Sec<'_, M> {
    mem.family_of(v)
}

/// How [`fence_join`] left the thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entered {
    /// A walk ended since the access was refused (`WALKS_ENDED` moved): try the access again. Not linked.
    Ended,
    /// No walk fences the VMO: try the access again. Not linked.
    NoWalk,
    /// Asleep on the walk and lending to the walker.
    Lent,
    /// Asleep on the walk, the lend refused (a chain too long, or the walker is the thread itself): woken at the walk's end all the same.
    Unlent,
}

/// Thread `me` (its node `id`) is held off by the walk that fences the node's VMO, whose walker is `walker`, with `WALKS_ENDED` `now` and `seen` when the
/// access was refused (both read in this hold of the family's lock, `kcore::fence::join`): it joins the walk's sleepers and lends its effective priority
/// to the walker, in the same hold. Whether the lend went through is kept in the node, for the leave.
pub fn fence_join<S: Sleepers + ?Sized, G: Graph>(
    s: &mut S,
    d: &G,
    (id, me): (S::Id, Tid),
    walker: Option<Tid>,
    (now, seen): (u64, u64),
    sink: &mut dyn FnMut(Change),
) -> Entered {
    match kcore::fence::join(s, id, walker, (now, seen)) {
        Join::Ended => Entered::Ended,
        Join::NoWalk => Entered::NoWalk,
        Join::Joined(w) => {
            let lent = w != me && donate::donate(d, (me, w), Kind::Fence, sink).is_ok();
            s.set_lent(id, lent);
            if lent {
                Entered::Lent
            } else {
                Entered::Unlent
            }
        }
    }
}

/// Thread `me` (its node `id`) leaves its wait, under the family's lock (killed, or after an end woke it: `woken`, read in this hold): off the list if no
/// end took it off, and its lend to the walker it lent to when it joined revoked if it is still in place (a lend of its to anyone else is left alone).
/// Whether it unlinked the node.
pub fn fence_leave<S: Sleepers + ?Sized, G: Graph>(
    s: &mut S,
    d: &G,
    (id, me): (S::Id, Tid),
    woken: bool,
    sink: &mut dyn FnMut(Change),
) -> bool {
    let unlinked = kcore::fence::leave(s, id, woken);
    let lent = s.lent(id);
    s.set_lent(id, false);
    if lent {
        fence_take_back(d, me, sink);
    }
    unlinked
}

/// A sleeper's own take-back of its lend as it leaves (after an end took its node off, the node is its own and no lock is needed): asleep, the thread's
/// one edge was the lend it made on joining, to that walker, so the fence edge it has now, if any, is that one.
pub fn fence_take_back<G: Graph>(d: &G, me: Tid, sink: &mut dyn FnMut(Change)) {
    if let Some(w) = donate::target(d, me) {
        fence_unlend(d, me, w, sink);
    }
}

/// Thread `t`'s lend to `walker`, if it is still in place, is revoked (a lend of `t`'s to another thread is left alone).
pub fn fence_unlend<G: Graph>(d: &G, t: Tid, walker: Tid, sink: &mut dyn FnMut(Change)) {
    donate::revoke_edge(d, t, |o| o.to == walker && o.kind == Kind::Fence, sink);
}
