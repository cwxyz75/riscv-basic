//! Threads a walk over a VMO's mappings holds off (T335 slice C, OD283: `FaultError::Fenced`): a write fault on a page a SNAPSHOT's source or child does
//! not own while the SNAPSHOT's walk runs, any access to the source of a `pager_supply` under way, and a kernel copy or a call on such a page. Such a
//! thread **sleeps** until a walk ends (`kcore::aspace::WALKS_ENDED` moves past the value it saw when it was refused), then tries again: it does not
//! spin, so a walker of lower priority than the threads it holds off still runs (and the walk is bounded: KW1). The walks' last sections wake the
//! sleepers (`ended`).
//!
//! The sleepers are registered in a small table of thread ids, so a walk's end wakes exactly them; one that finds the table full sleeps for at most
//! `RECHECK_NS` and looks again (a wake is never needed for correctness: the condition is re-read).

use super::*;
use core::sync::atomic::{AtomicU64, Ordering};

/// Room for this many threads held off at once; a thread beyond it sleeps by the deadline alone.
const SLOTS: usize = 64;

/// How long a thread held off sleeps before it looks again by itself (the backstop for a full table).
const RECHECK_NS: u64 = 10_000_000;

/// The threads asleep on a walk's end (0: a free slot).
static SLEEPERS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

/// Sleep until a walk over a VMO's mappings has ended since `seen` (the value of `WALKS_ENDED` when the access was refused), or the thread is killed.
/// An interrupt does not end it (the walk is bounded, KW1, as a lock is: a thread that ended its wait for an interrupt and tried again would spin
/// over a walker of lower priority). Whether a walk ended (false: the thread was killed, and the caller gives up). A kill is seen at the next
/// look, at most `RECHECK_NS` later (the thread is not in the wait table a kill wakes).
pub(super) fn wait(seen: u64) -> bool {
    let me = thread::current();
    let ended = || kcore::aspace::WALKS_ENDED.load(Ordering::SeqCst) != seen;
    let mut slot: Option<usize> = None;
    let mut done = false;
    while !done {
        done = thread::wait_deadline_registered(
            || ended() || killed_now().is_some(),
            || {
                if slot.is_none() {
                    slot = claim(me);
                }
            },
            thread::now_ns().saturating_add(RECHECK_NS),
        );
    }
    if let Some(i) = slot {
        if let Some(s) = SLEEPERS.get(i) {
            s.store(0, Ordering::SeqCst);
        }
    }
    ended()
}

/// A free slot for thread `me`, taken (`None`: the table is full).
fn claim(me: u64) -> Option<usize> {
    SLEEPERS.iter().position(|s| {
        s.compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    })
}

/// A walk has ended (after its last section, with no lock held): every thread asleep on one is woken, and looks again.
pub(super) fn ended() {
    let mut batch = [0u64; 16];
    let mut n = 0usize;
    for s in &SLEEPERS {
        let t = s.load(Ordering::SeqCst);
        if t == 0 {
            continue;
        }
        if let Some(b) = batch.get_mut(n) {
            *b = t;
            n = n.saturating_add(1);
        }
        if n == batch.len() {
            wake(&batch);
            n = 0;
        }
    }
    if let Some(w) = batch.get(..n).filter(|w| !w.is_empty()) {
        wake(w);
    }
}

/// Wake `tids` (a thread that is not asleep is left alone), as `wake_pager_waiters` does.
fn wake(tids: &[u64]) {
    irq::off(|| crate::heap::nofail(|| thread::wake_many_quiet(tids)));
}
