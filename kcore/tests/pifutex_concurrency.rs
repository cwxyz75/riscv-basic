//! The PI futex under loom and shuttle (L23): a waiter that times out races the owner's unlock, and the owner's death races a timeout. Each of them
//! takes the waiter out of the queue exactly once, and the lock is never lost: it is handed over or the waiter has left. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test pifutex_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test pifutex_concurrency
#![cfg(any(loom, shuttle))]

use kcore::donate::{self, host::HostGraph};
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

/// One bucket: the table and the graph under one lock (the kernel's bucket lock with the `PI` lock inside it).
type Bucket = Arc<Mutex<(PiFutexes, HostGraph)>>;

fn setup() -> (Bucket, W) {
    let mut d = HostGraph::new();
    d.add(1, 5); // the owner
    d.add(2, 20); // the waiter
    let word = Arc::new(AtomicU64::new(0));
    let w = W(word);
    let mut pi = PiFutexes::new();
    assert_eq!(
        pi.lock(&d, &w, KEY, 1, |_| true, true, &mut |_| {}),
        Ok(Lock::Acquired)
    );
    assert!(matches!(
        pi.lock(&d, &w, KEY, 2, |_| true, true, &mut |_| {}),
        Ok(Lock::Blocked)
    ));
    (Arc::new(Mutex::new((pi, d))), w)
}

/// The waiter gives up (a deadline) while the owner unlocks: one of them takes it out of the queue, and the owner's priority returns to its base.
fn timeout_races_unlock() {
    let (b, w) = setup();
    let b2 = b.clone();
    let word = W(w.0.clone());
    let unlocker = thread::spawn(move || {
        let mut g = b2.lock().unwrap();
        let (pi, d) = &mut *g;
        matches!(
            pi.unlock(&*d, &word, KEY, 1, &mut |_| {}),
            Ok(Unlock::Handed { to: 2, .. })
        )
    });
    // the waiter's own wake-up path, as the kernel runs it: still queued means it gives up, else the owner left it an outcome
    let outcome = {
        let mut g = b.lock().unwrap();
        let (pi, d) = &mut *g;
        if pi.still_waiting(2) {
            pi.cancel(&*d, 2, Some(&W(w.0.clone())), &mut |_| {});
            None
        } else {
            pi.take_outcome(2)
        }
    };
    let handed = unlocker.join().unwrap();
    let mut g = b.lock().unwrap();
    let (pi, d) = &mut *g;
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
        donate::eff(&*d, 1),
        Some(5),
        "the owner is back at its base priority"
    );
    assert!(!pi.still_waiting(2));
    d.audit().unwrap();
}

/// The owner dies while the waiter times out: the waiter leaves exactly once (woken with `Died`, or gone by its own cancel), the word is poisoned or
/// not, and nothing is left in the tables.
fn death_races_timeout() {
    let (b, w) = setup();
    let b2 = b.clone();
    let word = W(w.0.clone());
    let dier = thread::spawn(move || {
        let mut g = b2.lock().unwrap();
        let (pi, d) = &mut *g;
        let mut poison = false;
        while let Some((donor, key)) = match donate::first_donor(&*d, 1) {
            Some((x, donate::Kind::Pi(k))) => Some((x, k)),
            _ => None,
        } {
            poison |= pi.owner_died_one(&*d, (1, donor), key, None, &mut |_| {});
        }
        let mut woken = 0;
        pi.drain_wake_into(|w| woken += w.len());
        if poison {
            PiFutexes::poison(&word, 1);
        }
        woken
    });
    let gave_up = {
        let mut g = b.lock().unwrap();
        let (pi, d) = &mut *g;
        let mut n = 0;
        pi.cancel(&*d, 2, None::<&W>, &mut |_| n += 1);
        let changed = n != 0;
        changed
    };
    let woken = dier.join().unwrap();
    let mut g = b.lock().unwrap();
    let (pi, d) = &mut *g;
    // one of the two took the waiter out
    assert_eq!(usize::from(gave_up) + woken, 1, "taken out once");
    if woken == 1 {
        assert_eq!(pi.take_outcome(2), Some(Outcome::Died));
        assert!(w.0.load(Ordering::SeqCst) & OWNER_DIED != 0);
    }
    assert!(pi.is_empty(), "nothing is left queued");
    d.audit().unwrap();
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
    let (b, w) = setup();
    {
        let mut g = b.lock().unwrap();
        g.1.add(3, 30); // the late waiter
    }
    let (b2, b3) = (b.clone(), b.clone());
    let (wu, wl) = (W(w.0.clone()), W(w.0.clone()));
    // the owner's fast path: a compare-and-swap of its id to 0, with no lock of the bucket (user mode)
    let unlocker = thread::spawn(move || {
        if wu.cas(1, 0).is_ok() {
            return true;
        }
        // (it fell to the kernel: the unlock call, under the bucket lock)
        let mut g = b2.lock().unwrap();
        let (pi, d) = &mut *g;
        let _ = pi.unlock(&*d, &wu, KEY, 1, &mut |_| {});
        false
    });
    let late = thread::spawn(move || {
        let mut g = b3.lock().unwrap();
        let (pi, d) = &mut *g;
        // (the lock call the kernel gets when the fast-path compare-and-swap of 0 to its id fails)
        matches!(
            pi.lock(&*d, &wl, KEY, 3, |_| true, true, &mut |_| {}),
            Ok(Lock::Blocked)
        )
    });
    {
        let mut g = b.lock().unwrap();
        let (pi, d) = &mut *g;
        pi.cancel(&*d, 2, Some(&W(w.0.clone())), &mut |_| {});
    }
    let fast = unlocker.join().unwrap();
    let queued = late.join().unwrap();
    let mut g = b.lock().unwrap();
    let (pi, d) = &mut *g;
    let word = w.0.load(Ordering::SeqCst);
    assert!(!pi.still_waiting(2), "the waiter that gave up is gone");
    if pi.still_waiting(3) {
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
    d.audit().unwrap();
    pi.audit(&*d).unwrap();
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
