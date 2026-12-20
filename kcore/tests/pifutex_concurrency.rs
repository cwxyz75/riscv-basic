//! The PI futex under loom and shuttle (L23): a waiter that times out races the owner's unlock, and the owner's death races a timeout. Each of them
//! takes the waiter out of the queue exactly once, and the lock is never lost: it is handed over or the waiter has left; a change of a waiter's priority marks
//! its node (from the donation graph's sink, with no bucket lock) and races the unlock that picks the head (NR10). The waiters are their threads' own nodes,
//! made before the model's threads run. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test pifutex_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test pifutex_concurrency
#![cfg(any(loom, shuttle))]

use kcore::donate::{self, host::HostGraph, Change};
use kcore::futex::{Arena, FutexNode};
use kcore::pifutex::{Lock, Outcome, PiFutexes, Unlock, Word, OWNER_DIED, OWNER_MASK};
use kcore::sync::{AtomicU64, Ordering};

#[cfg(loom)]
use loom::{
    sync::{Arc, Mutex},
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{Arc, Mutex},
    thread,
};

struct W(Arc<AtomicU64>);
impl Word for W {
    fn load(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
    fn cas(&self, old: u64, new: u64) -> Result<u64, u64> {
        self.0
            .compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst)
    }
}

const KEY: (u64, u64) = (1, 0x1000);

/// One bucket: the table under the bucket's lock, the donation graph (its own locks, as the kernel's: a change of priority is made with no bucket lock) and the
/// nodes of the threads (made before the model's threads run).
struct Bucket {
    pi: Mutex<PiFutexes>,
    d: HostGraph,
    arena: Arena,
}

impl Bucket {
    fn node(&self, t: u64) -> &'static FutexNode {
        self.arena.get(t).unwrap()
    }
    /// The sink the kernel makes: a change of a thread's effective priority marks its node, if it is a queued PI waiter.
    fn mark(&self, c: Change) {
        if let Some(n) = self.arena.get(c.tid) {
            n.mark_stale();
        }
    }
    fn lock(&self, pi: &mut PiFutexes, w: &W, t: u64) -> Result<Lock, kcore::pifutex::PiError> {
        pi.lock(
            (&self.arena, &self.d),
            w,
            KEY,
            self.node(t),
            |_| true,
            true,
            (&mut |c| self.mark(c), &mut |_| {}),
        )
    }
    fn unlock(
        &self,
        pi: &mut PiFutexes,
        w: &W,
        t: u64,
        woken: &mut usize,
    ) -> Result<Unlock, kcore::pifutex::PiError> {
        pi.unlock(
            (&self.arena, &self.d),
            w,
            KEY,
            t,
            (&mut |c| self.mark(c), &mut |p| *woken += p.len()),
        )
    }
    fn cancel(&self, pi: &mut PiFutexes, t: u64, w: Option<&W>) {
        pi.cancel((&self.arena, &self.d), self.node(t), w, &mut |c| {
            self.mark(c)
        });
    }
}

/// A bucket of `threads` (thread, base priority), thread 1 the owner of the lock and every other thread a waiter that is queued.
fn setup(threads: &[(u64, u8)], waiters: &[u64]) -> (Arc<Bucket>, W) {
    let mut d = HostGraph::new();
    for &(t, b) in threads {
        d.add(t, b);
    }
    let b = Arc::new(Bucket {
        pi: Mutex::new(PiFutexes::new(0)),
        d,
        arena: Arena::of(threads.iter().map(|&(t, _)| t)),
    });
    let word = Arc::new(AtomicU64::new(0));
    let w = W(word);
    {
        let mut pi = b.pi.lock().unwrap();
        assert_eq!(b.lock(&mut pi, &w, 1), Ok(Lock::Acquired));
        for &t in waiters {
            assert!(matches!(b.lock(&mut pi, &w, t), Ok(Lock::Blocked)));
        }
    }
    (b, w)
}

/// The waiter gives up (a deadline) while the owner unlocks: one of them takes it out of the queue, and the owner's priority returns to its base.
fn timeout_races_unlock() {
    let (b, w) = setup(&[(1, 5), (2, 20)], &[2]);
    let b2 = b.clone();
    let word = W(w.0.clone());
    let unlocker = thread::spawn(move || {
        let mut pi = b2.pi.lock().unwrap();
        let mut woken = 0;
        matches!(
            b2.unlock(&mut pi, &word, 1, &mut woken),
            Ok(Unlock::Handed { to: 2, .. })
        )
    });
    // the waiter's own wake-up path, as the kernel runs it: still queued means it gives up, else the owner left it an outcome
    let outcome = {
        let mut pi = b.pi.lock().unwrap();
        if PiFutexes::still_waiting(b.node(2)) {
            b.cancel(&mut pi, 2, Some(&W(w.0.clone())));
            None
        } else {
            PiFutexes::take_outcome(b.node(2))
        }
    };
    let handed = unlocker.join().unwrap();
    let pi = b.pi.lock().unwrap();
    if handed {
        // the owner got there first: the waiter was granted the lock
        assert_eq!(outcome, Some(Outcome::Granted));
        assert_eq!(w.0.load(Ordering::SeqCst) & OWNER_MASK, 2);
    } else {
        // the waiter got there first: it left, and the unlock found no queue and freed the word
        assert_eq!(outcome, None);
        assert_eq!(w.0.load(Ordering::SeqCst) & OWNER_MASK, 0);
    }
    assert_eq!(
        donate::eff(&b.d, 1),
        Some(5),
        "the owner is back at its base priority"
    );
    assert!(!PiFutexes::still_waiting(b.node(2)));
    assert!(pi.is_empty());
    b.d.audit().unwrap();
}

/// The owner dies while the waiter times out: the waiter leaves exactly once (woken with `Died`, or gone by its own cancel), the word is poisoned or
/// not, and nothing is left in the tables.
fn death_races_timeout() {
    let (b, w) = setup(&[(1, 5), (2, 20)], &[2]);
    let b2 = b.clone();
    let word = W(w.0.clone());
    let dier = thread::spawn(move || {
        let mut pi = b2.pi.lock().unwrap();
        let mut poison = false;
        let mut woken = 0;
        while let Some((donor, key)) = match donate::first_donor(&b2.d, 1) {
            Some((x, donate::Kind::Pi(k))) => Some((x, k)),
            _ => None,
        } {
            poison |= pi.owner_died_one(
                (&b2.arena, &b2.d),
                (1, donor),
                key,
                None,
                (&mut |c| b2.mark(c), &mut |p| woken += p.len()),
            );
        }
        if poison {
            PiFutexes::poison(&word, 1);
        }
        woken
    });
    let gave_up = {
        let mut pi = b.pi.lock().unwrap();
        let was = PiFutexes::still_waiting(b.node(2));
        b.cancel(&mut pi, 2, None::<&W>);
        was
    };
    let woken = dier.join().unwrap();
    let pi = b.pi.lock().unwrap();
    // one of the two took the waiter out
    assert_eq!(usize::from(gave_up) + woken, 1, "taken out once");
    if woken == 1 {
        assert_eq!(PiFutexes::take_outcome(b.node(2)), Some(Outcome::Died));
        assert!(w.0.load(Ordering::SeqCst) & OWNER_DIED != 0);
    }
    assert!(pi.is_empty(), "nothing is left queued");
    b.d.audit().unwrap();
}

#[cfg(loom)]
#[test]
fn loom_timeout_races_unlock() {
    loom::model(timeout_races_unlock);
}
#[cfg(loom)]
#[test]
fn loom_death_races_timeout() {
    loom::model(death_races_timeout);
}
#[cfg(shuttle)]
#[test]
fn shuttle_timeout_races_unlock() {
    shuttle::check_random(timeout_races_unlock, 3000);
}
#[cfg(shuttle)]
#[test]
fn shuttle_death_races_timeout() {
    shuttle::check_random(death_races_timeout, 3000);
}

/// T216 (1): the last waiter gives up (the word is found for it and cleared) while the owner unlocks in user mode, by the compare-and-swap of its id to 0
/// that the kernel is not asked about, and while a new waiter locks. Whatever the order: a futex with a waiter queued has `WAITERS` set (so the user-mode
/// unlock fails and falls to the kernel: no lost wake), and one with none queued has it clear; the lock is never freed with a waiter queued.
fn giveup_races_user_unlock_and_a_new_lock() {
    // (the late waiter, 3, has a node and a place in the graph and is not queued yet)
    let (b, w) = setup(&[(1, 5), (2, 20), (3, 30)], &[2]);
    let (b2, b3) = (b.clone(), b.clone());
    let (wu, wl) = (W(w.0.clone()), W(w.0.clone()));
    // the owner's fast path: a compare-and-swap of its id to 0, with no lock of the bucket (user mode)
    let unlocker = thread::spawn(move || {
        if wu.cas(1, 0).is_ok() {
            return true;
        }
        // (it fell to the kernel: the unlock call, under the bucket lock)
        let mut pi = b2.pi.lock().unwrap();
        let mut woken = 0;
        let _ = b2.unlock(&mut pi, &wu, 1, &mut woken);
        false
    });
    let late = thread::spawn(move || {
        let mut pi = b3.pi.lock().unwrap();
        // (the lock call the kernel gets when the fast-path compare-and-swap of 0 to its id fails)
        matches!(b3.lock(&mut pi, &wl, 3), Ok(Lock::Blocked))
    });
    {
        let mut pi = b.pi.lock().unwrap();
        b.cancel(&mut pi, 2, Some(&W(w.0.clone())));
    }
    let fast = unlocker.join().unwrap();
    let queued = late.join().unwrap();
    let pi = b.pi.lock().unwrap();
    let word = w.0.load(Ordering::SeqCst);
    assert!(
        !PiFutexes::still_waiting(b.node(2)),
        "the waiter that gave up is gone"
    );
    if PiFutexes::still_waiting(b.node(3)) {
        assert!(queued, "queued only by its own lock");
        assert!(
            word & kcore::pifutex::WAITERS != 0,
            "a waiter is queued and the word says so: {word:#x}"
        );
        assert!(word & OWNER_MASK != 0, "and the lock is held by somebody");
    } else {
        // (nobody queued: it was handed the lock, or it found the word free and took it, or it never queued)
        assert!(
            word & kcore::pifutex::WAITERS == 0,
            "no waiter and no WAITERS bit: {word:#x} (fast unlock {fast})"
        );
    }
    b.d.audit().unwrap();
    pi.audit(&b.arena, &b.d).unwrap();
}

#[cfg(loom)]
#[test]
fn loom_giveup_races_user_unlock_and_a_new_lock() {
    loom::model(giveup_races_user_unlock_and_a_new_lock);
}
#[cfg(shuttle)]
#[test]
fn shuttle_giveup_races_user_unlock_and_a_new_lock() {
    shuttle::check_random(giveup_races_user_unlock_and_a_new_lock, 3000);
}

/// NR10: a waiter's priority is raised (a base priority set: the donation graph's sink marks its node, with no bucket lock) while the owner unlocks. The unlock
/// picks the head at the moment it takes the bucket's lock: the raised waiter if it has been filed again by then (its thread took the lock first), and the
/// waiter filed before it if not (the unlock was first, and the raised one is still filed at its old priority). Never a waiter lost, never both, and the queue
/// that is left audits, whichever came first; once the marked waiter has filed itself again it is first.
fn a_raise_races_the_unlock_that_picks_the_head() {
    let (b, w) = setup(&[(1, 5), (2, 20), (3, 10)], &[2, 3]);
    let (b2, b3) = (b.clone(), b.clone());
    let word = W(w.0.clone());
    let unlocker = thread::spawn(move || {
        let mut pi = b2.pi.lock().unwrap();
        let mut woken = 0;
        match b2.unlock(&mut pi, &word, 1, &mut woken) {
            Ok(Unlock::Handed { to }) => to,
            other => panic!("{other:?}"),
        }
    });
    // the raise of 3 to the highest priority, then its thread files it again under the bucket's lock (it runs when its wake-up arrives)
    let raiser = thread::spawn(move || {
        donate::set_base(&b3.d, 3, 50, &mut |c| b3.mark(c));
        let mut pi = b3.pi.lock().unwrap();
        if b3.node(3).is_stale() {
            pi.refile((&b3.arena, &b3.d), b3.node(3));
        }
    });
    raiser.join().unwrap();
    let to = unlocker.join().unwrap();
    assert!(to == 2 || to == 3, "{to}");
    let mut pi = b.pi.lock().unwrap();
    // the one that was not handed the lock is still queued, lends to the new owner, and the new owner is the word's
    let other = 5 - to;
    assert_eq!(PiFutexes::take_outcome(b.node(to)), Some(Outcome::Granted));
    assert!(PiFutexes::still_waiting(b.node(other)));
    assert_eq!(w.0.load(Ordering::SeqCst) & OWNER_MASK, to);
    assert_eq!(donate::target(&b.d, other), Some(to));
    // (a waiter the unlock raced is filed again when its thread runs, which it has: nothing is left marked that is filed wrong)
    for t in [2, 3] {
        if PiFutexes::still_waiting(b.node(t)) && b.node(t).is_stale() {
            pi.refile((&b.arena, &b.d), b.node(t));
        }
    }
    b.d.audit().unwrap();
    pi.audit(&b.arena, &b.d).unwrap();
}

#[cfg(loom)]
#[test]
fn loom_a_raise_races_the_unlock_that_picks_the_head() {
    let mut m = loom::model::Builder::new();
    m.preemption_bound = Some(3);
    m.check(a_raise_races_the_unlock_that_picks_the_head);
}
#[cfg(shuttle)]
#[test]
fn shuttle_a_raise_races_the_unlock_that_picks_the_head() {
    shuttle::check_random(a_raise_races_the_unlock_that_picks_the_head, 3000);
}
