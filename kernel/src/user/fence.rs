//! Threads a walk over a VMO's mappings holds off (T335 slice C, OD283, OD284: `FaultError::Fenced`): a write fault on a page a SNAPSHOT's source or child
//! does not own while the SNAPSHOT's walk runs, any access to the source of a `pager_supply` under way, and a kernel copy or a call on such a page.
//! Such a thread **sleeps until the walk ends, lending its effective priority to the walker** (the thread that runs the walk, registered by the fenced
//! VMO's id in `UserState::walkers` in the section that put the fence up), through the donation graph, as a PI futex's waiter lends to the owner (`ksys::fence`): a walker of low priority that a busier thread would
//! keep off its hart runs at the priority of the best thread it holds off, so the wait is bounded by the walk (KW1), not by the busy thread.
//!
//! No table, no cap and no timed look: the sleepers are an intrusive list through their own thread records, by the fenced VMO (`ksys::fence`), woken
//! by id when the walk's last section has run (`ended`); a sleeper whose lend the graph refused is on the list all the same.

use super::*;
use core::sync::atomic::Ordering;

/// Sleep until the walk that fences the VMO the fence's need names has ended (`need.vmo` the fenced VMO, `need.page` the value of `WALKS_ENDED` when
/// the access was refused), lending the walker this thread's priority, or until the thread is killed. An interrupt does not end it (the walk is
/// bounded). Whether the walk ended (false: the thread was killed, and the caller gives up).
pub(super) fn wait(need: kcore::aspace::PagerNeed) -> bool {
    let me = thread::current();
    let (vmo, seen) = (need.vmo, need.page);
    let ended = move || kcore::aspace::WALKS_ENDED.load(Ordering::SeqCst) != seen;
    loop {
        if let Some(r) = enter(me, vmo, ended) {
            return r;
        }
        thread::wait_deadline_private(
            || {
                with_state(|s| {
                    !ksys::fence::is_fenced(&s.fence_links, me) || killed_in(s).is_some()
                })
            },
            u64::MAX,
        );
        // (woken by the walk's end, or killed: the thread leaves the walk, and its lend goes if the end has not taken it back already)
        let killed = any_state(|s| {
            irq::off(|| {
                thread::pi_op(|d, sink| {
                    ksys::fence::fence_leave((&mut s.fence_links, &mut s.walkers), d, me, sink)
                })
            });
            killed_in(s).is_some()
        });
        if killed {
            return false;
        }
        if ended() {
            return true;
        }
    }
}

/// The look and the joining, in one hold of the object lock (the walk's end takes its sleepers off under it): `Some` when the thread does not sleep
/// (the walk has ended or no walk fences the VMO: true; killed: false). A frame of its own (KT13).
#[inline(never)]
fn enter(me: u64, vmo: u64, ended: impl Fn() -> bool) -> Option<bool> {
    any_state(|s| {
        if ended() {
            return Some(true);
        }
        if killed_in(s).is_some() {
            return Some(false);
        }
        let entered = irq::off(|| {
            thread::pi_op(|d, sink| {
                ksys::fence::fence_enter((&mut s.fence_links, &mut s.walkers), d, (me, vmo), sink)
            })
        });
        match entered {
            ksys::fence::Entered::NoWalk => Some(true),
            ksys::fence::Entered::Lent => None,
            ksys::fence::Entered::Unlent => {
                // (SCHED-SMP-SPEC 4.8's diagnostic: a lend the graph refused; the thread is still woken at the walk's end)
                thread::DONATIONS_REFUSED.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    })
}

/// Room for `n` more walk records (before the call that puts a fence up: NO_MEMORY, nothing changed).
pub(super) fn reserve(walkers: &mut ksys::fence::Walkers, n: usize) -> Result<(), Status> {
    walkers.reserve(n).map_err(|_| Status::NoMemory)
}

/// The calling thread walks the VMOs `vmos` fence (in the section that put the fence up, after `reserve`).
pub(super) fn register(walkers: &mut ksys::fence::Walkers, vmos: &[u64]) {
    ksys::fence::register(walkers, vmos, thread::current());
}

/// The walk the calling thread ran over the VMOs `vmos` has ended (after its last section, with no lock held): its sleepers are taken off, 16 at a
/// time, woken, and then their lends to this thread taken back with no lock held but the graph's (so that this thread, back at its own priority, is
/// not preempted holding the object lock the woken threads need); then the records go.
pub(super) fn ended(vmos: &[u64]) {
    let walker = thread::current();
    loop {
        let mut batch = [0u64; 16];
        let n = any_state(|s| {
            let mut n = 0usize;
            for &v in vmos {
                let rest = batch.get_mut(n..).unwrap_or(&mut []);
                n = n.saturating_add(ksys::fence::fence_wake(
                    (&mut s.fence_links, &mut s.walkers),
                    v,
                    rest,
                ));
            }
            n
        });
        let Some(w) = batch.get(..n).filter(|w| !w.is_empty()) else {
            break;
        };
        super::wake::wake_ids(w);
        irq::off(|| {
            thread::pi_op(|d, sink| {
                for &t in w {
                    ksys::fence::fence_unlend(d, t, walker, sink);
                }
            })
        });
        // (one drain: a pass short of a full batch saw the lists empty, and no thread joins this walk after its end's bump. A thread on a list now
        // joined a second walk of the VMO that took the record over (`ksys::fence::register`): that walk's end wakes it, not this one, which would
        // only wake it again and again while that walk runs)
        if n < batch.len() {
            break;
        }
    }
    any_state(|s| ksys::fence::unregister(&mut s.walkers, vmos, walker));
}
