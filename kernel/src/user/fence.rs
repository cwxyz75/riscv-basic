//! Threads a walk over a VMO's mappings holds off (T335 slice C, OD283, OD284: `FaultError::Fenced`): a write fault on a page a SNAPSHOT's source or child
//! does not own while the SNAPSHOT's walk runs, any access to the source of a `pager_supply` under way, and a kernel copy or a call on such a page.
//! Such a thread **sleeps until the walk ends, lending its effective priority to the walker** (the thread that runs the walk, registered by the fenced
//! VMO's id in `UserState::walkers` in the section that put the fence up), through the donation graph, as a PI futex's waiter lends to the owner (`ksys::fence`): a walker of low priority that a busier thread would
//! keep off its hart runs at the priority of the best thread it holds off, so the wait is bounded by the walk (KW1), not by the busy thread.
//!
//! No table and no timed look: a sleeper is one of the walker's donors with its record marked (`UThread::fence`), woken by tid when the walk's last
//! section has run (`ended`), which takes every such donor off. A sleeper whose lend the graph refused (a chain of lends into it already as long as
//! the graph allows) is not a donor: it sleeps on the kernel's fence queue instead, woken whole at every walk's end, and looks again.

use super::*;
use core::sync::atomic::{AtomicUsize, Ordering};

/// The wait queue of the sleepers whose lend was refused (`thread::new_queue`, made at boot by `init`).
static UNLENT: AtomicUsize = AtomicUsize::new(usize::MAX);

/// Make the fence's wait queue (once, at boot).
pub fn init() {
    UNLENT.store(thread::new_queue(), Ordering::SeqCst);
}

/// Sleep until the walk that fences the VMO the fence's need names has ended (`need.vmo` the fenced VMO, `need.page` the value of `WALKS_ENDED` when
/// the access was refused), lending the walker this thread's priority, or until the thread is killed. An interrupt does not end it (the walk is bounded). Whether
/// the walk ended (false: the thread was killed, and the caller gives up).
pub(super) fn wait(need: kcore::aspace::PagerNeed) -> bool {
    let me = thread::current();
    let (vmo, seen) = (need.vmo, need.page);
    let ended = move || kcore::aspace::WALKS_ENDED.load(Ordering::SeqCst) != seen;
    loop {
        match enter(me, vmo, ended) {
            Enter::Ended => return true,
            Enter::Killed => return false,
            Enter::Unlent => {
                // (the lend was refused: wait on the queue every walk's end wakes, then look again)
                crate::bkl::released(|| thread::wait_until(UNLENT.load(Ordering::SeqCst), ended));
                continue;
            }
            Enter::Lent => {}
        }
        thread::wait_deadline_private(
            || with_state(|s| !ksys::fence::is_fenced(&s.threads, me) || killed_in(s).is_some()),
            u64::MAX,
        );
        // (woken by the walk's end, which took the mark and the lend, or killed: then they go here)
        let killed = any_state(|s| {
            irq::off(|| {
                thread::pi_op(|d, sink| ksys::fence::fence_leave(&mut s.threads, d, me, sink))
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

/// How `enter` left the thread.
enum Enter {
    /// The walk has ended already.
    Ended,
    /// The thread was killed.
    Killed,
    /// Marked and lending to the walker: sleep until the walk's end takes it off.
    Lent,
    /// The graph refused the lend, or no walker is registered for the VMO (no mark is left): sleep on the fence queue.
    Unlent,
}

/// The look, the mark and the lend, in one hold of the object lock (the walk's end takes its sleepers off under it). A frame of its own (KT13).
#[inline(never)]
fn enter(me: u64, vmo: u64, ended: impl Fn() -> bool) -> Enter {
    any_state(|s| {
        if ended() {
            return Enter::Ended;
        }
        if killed_in(s).is_some() {
            return Enter::Killed;
        }
        let Some(&walker) = s.walkers.get(&vmo) else {
            return Enter::Unlent;
        };
        let lent = irq::off(|| {
            thread::pi_op(|d, sink| {
                let lent = ksys::fence::fence_enter(&mut s.threads, d, (me, walker), sink);
                if !lent {
                    ksys::fence::fence_leave(&mut s.threads, d, me, sink);
                }
                lent
            })
        });
        if lent {
            Enter::Lent
        } else {
            Enter::Unlent
        }
    })
}

/// Room for `n` more walkers (before the call that puts a fence up: NO_MEMORY, nothing changed).
pub(super) fn reserve(walkers: &mut kcore::fmap::FMap<u64, u64>, n: usize) -> Result<(), Status> {
    walkers.reserve(n).map_err(|_| Status::NoMemory)
}

/// The calling thread walks the VMOs `vmos` fence (in the section that put the fence up, after `reserve`).
pub(super) fn register(walkers: &mut kcore::fmap::FMap<u64, u64>, vmos: &[u64]) {
    let me = thread::current();
    for &v in vmos {
        walkers.insert_reserved(v, me);
    }
}

/// The walk the calling thread ran over the VMOs `vmos` has ended (after its last section, with no lock held): they have no walker any more, every
/// thread asleep on the walk is taken off (its mark and its lend) and woken, and the sleepers whose lend was refused look again.
pub(super) fn ended(vmos: &[u64]) {
    let walker = thread::current();
    any_state(|s| {
        for v in vmos {
            if s.walkers.get(v) == Some(&walker) {
                s.walkers.remove(v);
            }
        }
    });
    loop {
        let mut batch = [0u64; 16];
        let n = any_state(|s| {
            irq::off(|| {
                thread::pi_op(|d, sink| {
                    ksys::fence::fence_wake(&mut s.threads, d, walker, &mut batch, sink)
                })
            })
        });
        let Some(w) = batch.get(..n).filter(|w| !w.is_empty()) else {
            break;
        };
        irq::off(|| crate::heap::nofail(|| thread::wake_many_quiet(w)));
    }
    thread::wake_all(UNLENT.load(Ordering::SeqCst));
}
