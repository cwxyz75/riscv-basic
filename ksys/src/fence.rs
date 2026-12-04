//! The threads a walk over a VMO's mappings holds off (T335 slice C, OD283, OD284): a thread whose access met the fence (`FaultError::Fenced`), or whose
//! call a walk refused, sleeps until the walk ends **lending its effective priority to the walker** (the thread that runs the walk) through the
//! donation graph, as a PI futex's waiter lends to the owner and a `channel_call` caller to its server (SCHED-SMP-SPEC 4.8): a walker of low priority
//! that a busier thread would keep off its hart runs at the priority of the best thread it holds off.
//!
//! **No table and no cap.** Each fenced VMO has a record (`WalkRec`, in `UserState::walkers`: the walker and the head of its sleepers), and the sleepers
//! form an intrusive list through their own thread records (`UThread::fence_next`/`fence_prev`): joining, leaving and waking allocate nothing and cost
//! what they touch. A thread whose lend the graph refuses (a chain of lends into it already as long as the graph allows) is on the list all the same,
//! and is woken with the rest. Pure: the kernel holds the object lock, takes the graph's lock (`sink` applies the priority changes) and wakes by id.

use crate::state::Threads;
use kcore::donate::{Change, Changes, Donations};
use kcore::fmap::FMap;
use kcore::sched::Tid;

/// A VMO a walk fences: its walker, and the first of the threads asleep on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalkRec {
    pub walker: Tid,
    head: Option<Tid>,
}

/// The walk records, by the fenced VMO's id.
pub type Walkers = FMap<u64, WalkRec>;

/// The calling thread `walker` walks the VMOs `vmos` fence (in the section that put the fence up, after `Walkers::reserve`). A record still there
/// belongs to an earlier walk of the same VMO that has ended (its mark is down, or this walk could not have begun) but whose end has not yet woken its
/// sleepers (that is done after the walk's last section, with nothing held): this walk takes the record over **with its list**, so the sleepers stay
/// reachable. Whichever end comes first wakes them; each takes back its own lend as it leaves (`UThread::fence_lent`), and a sleeper of this walk that
/// the earlier end woke finds this walk still running and joins it again.
pub fn register(walkers: &mut Walkers, vmos: &[u64], walker: Tid) {
    for &v in vmos {
        match walkers.get_mut(&v) {
            Some(r) => r.walker = walker,
            None => {
                let _ = walkers.insert_reserved(v, WalkRec { walker, head: None });
            }
        }
    }
}

/// How `fence_enter` left the thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Entered {
    /// No walk fences the VMO (it has ended): look again.
    NoWalk,
    /// Asleep on the walk and lending to the walker.
    Lent,
    /// Asleep on the walk, the lend refused (a chain too long, or the walker is the thread itself): woken at the walk's end all the same.
    Unlent,
}

/// Thread `me` is held off by the walk that fences VMO `vmo`: it joins the walk's sleepers and lends its effective priority to the walker.
pub fn fence_enter(
    (threads, walkers): (&mut Threads, &mut Walkers),
    d: &mut Donations,
    (me, vmo): (Tid, u64),
    sink: &mut dyn FnMut(&[Change]),
) -> Entered {
    let Some(rec) = walkers.get_mut(&vmo) else {
        return Entered::NoWalk;
    };
    let (walker, old_head) = (rec.walker, rec.head);
    let Some(t) = threads.get_mut(&me) else {
        return Entered::NoWalk;
    };
    t.fence = Some(vmo);
    t.fence_woken = false;
    t.fence_prev = None;
    t.fence_next = old_head;
    rec.head = Some(me);
    if let Some(h) = old_head.and_then(|h| threads.get_mut(&h)) {
        h.fence_prev = Some(me);
    }
    let mut ch = Changes::default();
    let lent = walker != me && d.donate_into(me, walker, &mut ch).is_ok();
    sink(ch.as_slice());
    if let Some(t) = threads.get_mut(&me) {
        t.fence_lent = lent;
    }
    if lent {
        Entered::Lent
    } else {
        Entered::Unlent
    }
}

/// Is thread `me` still asleep on a walk (not yet woken by its end)?
pub fn is_fenced(threads: &Threads, me: Tid) -> bool {
    threads
        .get(&me)
        .is_some_and(|t| t.fence.is_some() && !t.fence_woken)
}

/// Thread `me` leaves its wait (woken, killed): off the walk's sleepers if the end has not taken it off already, its mark cleared, and its lend to
/// the walker it lent to when it joined revoked if it is still in place (a lend of its to anyone else is left alone).
pub fn fence_leave(
    (threads, walkers): (&mut Threads, &mut Walkers),
    d: &mut Donations,
    me: Tid,
    sink: &mut dyn FnMut(&[Change]),
) {
    let Some(t) = threads.get_mut(&me) else {
        return;
    };
    let Some(vmo) = t.fence.take() else {
        return;
    };
    let woken = core::mem::take(&mut t.fence_woken);
    let (prev, next) = (t.fence_prev.take(), t.fence_next.take());
    let lent = core::mem::take(&mut t.fence_lent);
    if !woken {
        unlink((threads, walkers), vmo, (prev, next));
    }
    // (asleep, the thread's one edge is the lend it made on joining: to that walker, whichever walk holds the record now)
    if let Some(w) = d.target(me).filter(|_| lent) {
        fence_unlend(d, me, w, sink);
    }
}

/// A thread's record goes (it ended) while it is still on a walk's list of sleepers: it is taken off, so the list stays whole (its lend goes with its
/// node in the graph, `Donations::remove_thread`).
pub(crate) fn forget((threads, walkers): (&mut Threads, &mut Walkers), t: &mut crate::UThread) {
    t.fence_lent = false;
    if let (Some(vmo), false) = (t.fence.take(), core::mem::take(&mut t.fence_woken)) {
        let (prev, next) = (t.fence_prev.take(), t.fence_next.take());
        unlink((threads, walkers), vmo, (prev, next));
    }
}

/// Take a sleeper (its neighbours `prev`, `next`) off VMO `vmo`'s list.
fn unlink(
    (threads, walkers): (&mut Threads, &mut Walkers),
    vmo: u64,
    (prev, next): (Option<Tid>, Option<Tid>),
) {
    match prev.and_then(|p| threads.get_mut(&p)) {
        Some(p) => p.fence_next = next,
        None => {
            if let Some(r) = walkers.get_mut(&vmo) {
                r.head = next;
            }
        }
    }
    if let Some(n) = next.and_then(|n| threads.get_mut(&n)) {
        n.fence_prev = prev;
    }
}

/// The walk that fences VMO `vmo` has ended: up to `out.len()` of its sleepers are taken off the list, marked woken and written to `out`, for the
/// kernel to wake and then to take their lends back (`fence_unlend`). How many; the kernel calls again until none is left. Each call costs what it
/// takes.
pub fn fence_wake(
    (threads, walkers): (&mut Threads, &mut Walkers),
    vmo: u64,
    out: &mut [Tid],
) -> usize {
    let Some(rec) = walkers.get_mut(&vmo) else {
        return 0;
    };
    let mut n = 0usize;
    while let (Some(slot), Some(t)) = (out.get_mut(n), rec.head) {
        let next = threads.get_mut(&t).and_then(|r| {
            r.fence_woken = true;
            r.fence_prev = None;
            r.fence_next.take()
        });
        rec.head = next;
        if let Some(nx) = next.and_then(|x| threads.get_mut(&x)) {
            nx.fence_prev = None;
        }
        *slot = t;
        n = n.saturating_add(1);
    }
    n
}

/// The walker of the walk that fences VMO `vmo` (`None`: none does).
pub fn walker_of(walkers: &Walkers, vmo: u64) -> Option<Tid> {
    walkers.get(&vmo).map(|r| r.walker)
}

/// The walk over `vmos` has ended and its sleepers have been woken: their records go (a record with a sleeper left is kept: `fence_wake` again).
pub fn unregister(walkers: &mut Walkers, vmos: &[u64], walker: Tid) {
    for v in vmos {
        if walkers
            .get(v)
            .is_some_and(|r| r.walker == walker && r.head.is_none())
        {
            walkers.remove(v);
        }
    }
}

/// Thread `t`'s lend to `walker`, if it is still in place, is revoked (a lend of `t`'s to another thread is left alone).
pub fn fence_unlend(d: &mut Donations, t: Tid, walker: Tid, sink: &mut dyn FnMut(&[Change])) {
    if d.target(t) == Some(walker) {
        let mut ch = Changes::default();
        d.revoke_into(t, &mut ch);
        sink(ch.as_slice());
    }
}
