//! The PI futex against an independent reference (L23, PF1, PF2): random lock, unlock, give-up and owner-death steps over a few threads and
//! futexes; the reference keeps the owner and the queue of each futex as plain lists and **recomputes every effective priority from the
//! blocked-on edges** after each step, and the real structure (`PiFutexes` over `Donations`) must agree.
mod common;
use common::{Rng, SEEDS, STEPS};
use kcore::donate::Donations;
use kcore::pifutex::{
    Lock, Outcome, Owner, PiError, PiFutexes, Unlock, Word, MAX_TID, OWNER_DIED, OWNER_MASK,
    WAITERS,
};
use std::cell::Cell;
use std::collections::BTreeMap;

struct W(Cell<u64>);
impl Word for W {
    fn load(&self) -> u64 {
        self.0.get()
    }
    fn cas(&self, old: u64, new: u64) -> Result<u64, u64> {
        if self.0.get() == old {
            self.0.set(new);
            Ok(old)
        } else {
            Err(self.0.get())
        }
    }
}

const THREADS: u64 = 6;
const KEYS: u64 = 3;

#[derive(Default)]
struct Reference {
    base: BTreeMap<u64, u8>,
    /// per key: the owner and the queue, best first
    owner: BTreeMap<u64, u64>,
    queue: BTreeMap<u64, Vec<u64>>,
    dead: BTreeMap<u64, bool>,
    /// keys whose word user code rewrote outside the protocol (to this thread): the kernel's record is stale until the next call on the key
    stale: BTreeMap<u64, u64>,
}

impl Reference {
    /// The thread `t` is blocked on, if it is queued somewhere.
    /// Who the word says owns the key.
    fn word_owner(&self, k: u64) -> Option<u64> {
        self.stale.get(&k).copied().or(self.owner.get(&k).copied())
    }
    fn blocked_on(&self, t: u64) -> Option<u64> {
        self.queue
            .iter()
            .find(|(_, q)| q.contains(&t))
            .map(|(k, _)| *k)
    }
    /// The effective priority of every thread, from the edges alone: the larger of the base and the effective priorities of those blocked on
    /// a futex it owns (the fixpoint of the definition).
    fn effs(&self) -> BTreeMap<u64, u8> {
        let mut eff = self.base.clone();
        loop {
            let mut changed = false;
            for (k, q) in &self.queue {
                let Some(o) = self.owner.get(k) else { continue };
                for t in q {
                    let e = eff[t];
                    if e > eff[o] {
                        eff.insert(*o, e);
                        changed = true;
                    }
                }
            }
            if !changed {
                return eff;
            }
        }
    }
    /// Would `t` waiting on `k` close a cycle (the owner is, through its own waits, waiting for `t`)?
    fn cycle(&self, t: u64, k: u64) -> bool {
        let mut at = self.owner[&k];
        for _ in 0..=THREADS {
            if at == t {
                return true;
            }
            match self.blocked_on(at) {
                Some(k2) => at = self.owner[&k2],
                None => return false,
            }
        }
        true
    }
}

fn apply(d: &Donations, r: &Reference, ctx: &str) {
    d.audit()
        .unwrap_or_else(|e| panic!("{ctx}: donations: {e}"));
    let want = r.effs();
    for t in 1..=THREADS {
        assert_eq!(d.eff(t), Some(want[&t]), "{ctx}: thread {t}");
    }
}

#[test]
fn random_pi_futex_steps_agree_with_the_recompute_everything_reference() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut pi = PiFutexes::new();
        let mut d = Donations::new();
        let mut r = Reference::default();
        let words: Vec<W> = (0..KEYS).map(|_| W(Cell::new(0))).collect();
        for t in 1..=THREADS {
            let b = rng.below(40) as u8;
            d.add_thread(t, b).unwrap();
            r.base.insert(t, b);
        }
        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            let t = 1 + rng.below(THREADS);
            let k = rng.below(KEYS);
            let key = (1, 0x1000 + 4 * k);
            let blocked = r.blocked_on(t).is_some();
            match rng.below(9) {
                // a runnable thread locks
                0 | 1 if !blocked => {
                    let res = pi.lock(
                        &mut d,
                        &words[k as usize],
                        key,
                        t,
                        |_| true,
                        true,
                        &mut |_| {},
                    );
                    let was_dead = r.dead.get(&k).copied().unwrap_or(false);
                    // a stale record is dissolved when a call reaches the queueing step: its waiters are ended
                    let mut ended: Vec<u64> = Vec::new();
                    if let Some(&t2) = r.stale.get(&k) {
                        if !was_dead && t != t2 {
                            ended = r.queue.remove(&k).unwrap_or_default();
                            r.owner.insert(k, t2);
                            r.stale.remove(&k);
                        }
                    }
                    let owner = r.word_owner(k);
                    if was_dead {
                        assert_eq!(res, Err(PiError::BadState), "{ctx}: a poisoned lock");
                    } else {
                        match owner {
                            None => {
                                assert_eq!(res, Ok(Lock::Acquired), "{ctx}");
                                r.owner.insert(k, t);
                            }
                            Some(o) if o == t => assert_eq!(res, Err(PiError::BadState), "{ctx}"),
                            Some(_) if r.cycle(t, k) => {
                                assert_eq!(
                                    res,
                                    Err(PiError::BadState),
                                    "{ctx}: a cycle is refused"
                                );
                            }
                            Some(_) => {
                                assert!(matches!(res, Ok(Lock::Blocked)), "{ctx}: {res:?}");
                                // arrival order: the hand-over picks the best effective priority at that time
                                r.queue.entry(k).or_default().push(t);
                            }
                        }
                    }
                    for w in &ended {
                        assert_eq!(pi.take_outcome(*w), Some(Outcome::Died), "{ctx}");
                    }
                    let mut got = Vec::new();
                    pi.drain_wake_into(|w| got.extend_from_slice(w));
                    got.sort();
                    let mut want = ended.clone();
                    want.sort();
                    assert_eq!(got, want, "{ctx}: the stale record's waiters are woken");
                }
                // user code stores to a contended word outside the protocol: an unlock by a plain store, then another thread's fast-path lock
                6 if !r.queue.get(&k).is_none_or(|q| q.is_empty())
                    && !r.stale.contains_key(&k)
                    && !r.dead.get(&k).copied().unwrap_or(false) =>
                {
                    let o = r.owner[&k];
                    let others: Vec<u64> = (1..=THREADS)
                        .filter(|&x| x != o && r.blocked_on(x).is_none())
                        .collect();
                    if !others.is_empty() {
                        let t2 = others[rng.below(others.len() as u64) as usize];
                        words[k as usize].0.set(t2 | WAITERS);
                        r.stale.insert(k, t2);
                    }
                }
                // a base priority changes (the graph recomputes what the donations make of it)
                7 => {
                    let b = 1 + rng.below(40) as u8;
                    r.base.insert(t, b);
                    let _ = d.set_base(t, b);
                }
                // a poll: a held lock is not waited for, nothing is queued, nothing donated
                8 if !blocked
                    && r.word_owner(k).is_some_and(|o| o != t)
                    && !r.dead.get(&k).copied().unwrap_or(false) =>
                {
                    let before = pi.len();
                    let res = pi.lock(
                        &mut d,
                        &words[k as usize],
                        key,
                        t,
                        |_| true,
                        false,
                        &mut |_| {},
                    );
                    assert_eq!(res, Ok(Lock::WouldBlock), "{ctx}");
                    assert_eq!(pi.len(), before, "{ctx}: a poll queues nothing");
                }
                // the owner unlocks
                2 | 3 if r.word_owner(k) == Some(t) && !blocked => {
                    let res = pi.unlock(&mut d, &words[k as usize], key, t, &mut |_| {});
                    let mut ended: Vec<u64> = Vec::new();
                    if r.stale.remove(&k).is_some() {
                        // the record was stale: its waiters end with `Died` and the unlock frees the word
                        ended = r.queue.remove(&k).unwrap_or_default();
                        r.owner.insert(k, t);
                        for w in &ended {
                            assert_eq!(pi.take_outcome(*w), Some(Outcome::Died), "{ctx}");
                        }
                        let mut got = Vec::new();
                        pi.drain_wake_into(|w| got.extend_from_slice(w));
                        got.sort();
                        let mut want = ended.clone();
                        want.sort();
                        assert_eq!(got, want, "{ctx}: the stale record's waiters are woken");
                    }
                    let _ = &ended;
                    let q = r.queue.entry(k).or_default();
                    if q.is_empty() {
                        assert_eq!(res, Ok(Unlock::Free), "{ctx}");
                        r.owner.remove(&k);
                        assert_eq!(words[k as usize].0.get() & OWNER_MASK, 0, "{ctx}");
                    } else {
                        // the waiter with the best effective priority now, first come among equals (recomputed from the edges)
                        let eff = r.effs();
                        let q = r.queue.entry(k).or_default();
                        let mut at = 0;
                        for (i, w) in q.iter().enumerate() {
                            if eff[w] > eff[&q[at]] {
                                at = i;
                            }
                        }
                        let first = q.remove(at);
                        match res {
                            Ok(Unlock::Handed { to, .. }) => {
                                assert_eq!(to, first, "{ctx}: PF2, the head gets it");
                                assert_eq!(pi.take_outcome(first), Some(Outcome::Granted), "{ctx}");
                            }
                            other => panic!("{ctx}: {other:?}"),
                        }
                        r.owner.insert(k, first);
                        assert_eq!(
                            words[k as usize].0.get() & OWNER_MASK,
                            first,
                            "{ctx}: the word names the new owner"
                        );
                    }
                    if r.queue.get(&k).is_some_and(|q| q.is_empty()) {
                        r.queue.remove(&k);
                    }
                }
                // a non-owner unlocks: refused
                2 if r.word_owner(k) != Some(t) && !blocked => {
                    let res = pi.unlock(&mut d, &words[k as usize], key, t, &mut |_| {});
                    assert_eq!(res, Err(PiError::NotOwner), "{ctx}");
                }
                // a waiter gives up
                4 if blocked => {
                    let kk = r.blocked_on(t).unwrap();
                    let key = (1, 0x1000 + 4 * kk);
                    pi.cancel(&mut d, t, &mut |_| {});
                    let q = r.queue.get_mut(&kk).unwrap();
                    q.retain(|&w| w != t);
                    if q.is_empty() {
                        r.queue.remove(&kk);
                    }
                    assert!(!pi.still_waiting(t), "{ctx} {key:?}");
                }
                // an owner dies (it is not blocked: dead threads do not wait)
                5 if !blocked && r.owner.values().any(|&o| o == t) => {
                    let (woken, _) = pi.owner_died(&mut d, t, |kk| {
                        let kcore::futex::Key::Private { addr, .. } = kk else {
                            return None;
                        };
                        Some(words[((addr - 0x1000) / 4) as usize].0.get())
                    });
                    let mut want: Vec<u64> = Vec::new();
                    let mut stale_woken: Vec<u64> = Vec::new();
                    for (kk, o) in r.owner.clone() {
                        if o != t {
                            continue;
                        }
                        if let Some(t2) = r.stale.remove(&kk) {
                            // the word names another thread now: the record is dissolved (the waiters end with `Died`), the word is not poisoned
                            let q = r.queue.remove(&kk).unwrap_or_default();
                            for w in &q {
                                stale_woken.push(*w);
                            }
                            r.owner.insert(kk, t2);
                            continue;
                        }
                        if let Some(q) = r.queue.remove(&kk) {
                            want.extend(q);
                            // the word is poisoned: that futex is dead until a test resets it
                            PiFutexes::poison(&words[kk as usize]);
                            assert!(words[kk as usize].0.get() & OWNER_DIED != 0, "{ctx}");
                            r.dead.insert(kk, true);
                            r.owner.remove(&kk);
                        } else {
                            // no waiters: no record, the dead owner's word stays (the next locker finds the owner dead): model it as free
                            words[kk as usize].0.set(0);
                            r.owner.remove(&kk);
                        }
                    }
                    let mut got: Vec<u64> = woken.into_iter().flat_map(|(_, w)| w).collect();
                    got.sort();
                    want.sort();
                    assert_eq!(
                        got, want,
                        "{ctx}: exactly the waiters of its futexes are woken"
                    );
                    let mut sw = Vec::new();
                    pi.drain_wake_into(|w| sw.extend_from_slice(w));
                    sw.sort();
                    stale_woken.sort();
                    assert_eq!(
                        sw, stale_woken,
                        "{ctx}: the waiters of a stale record are ended"
                    );
                    for t in &sw {
                        assert_eq!(pi.take_outcome(*t), Some(Outcome::Died), "{ctx}");
                    }
                    for t in &got {
                        assert_eq!(pi.take_outcome(*t), Some(Outcome::Died), "{ctx}");
                    }
                    // the dead thread leaves the graph and comes back as a new, idle one (ids are not reused in the kernel; here the model does)
                    let _ = d.remove_thread(t);
                    d.add_thread(t, r.base[&t]).unwrap();
                    // a poisoned futex becomes usable again when the test says so
                    for kk in 0..KEYS {
                        if r.dead.get(&kk).copied().unwrap_or(false) && rng.below(2) == 0 {
                            words[kk as usize].0.set(0);
                            r.dead.remove(&kk);
                        }
                    }
                }
                _ => {}
            }
            apply(&d, &r, &ctx);
            pi.audit(&d).unwrap_or_else(|e| panic!("{ctx}: {e}"));
            let queued: usize = r.queue.values().map(|q| q.len()).sum();
            assert_eq!(pi.len(), queued, "{ctx}");
        }
    }
}

/// OD289: the word is 64 bits and every thread id fits: the codec at ids near 2^62 - 1 (the last id, and ids that need bits above 32 and above 61 - 1),
/// through lock, contention (`WAITERS`), hand-over, unlock and the owner's death (`OWNER_DIED`).
#[test]
fn the_word_codec_at_thread_ids_near_2_pow_62() {
    assert_eq!(MAX_TID, (1 << 62) - 1);
    assert_eq!(OWNER_MASK, MAX_TID);
    assert_eq!(OWNER_DIED, 1 << 62);
    assert_eq!(WAITERS, 1 << 63);
    for base in [MAX_TID - 3, 1 << 32, (1 << 32) - 1, 1 << 61] {
        let (a, b, c) = (base, base + 1, base + 2);
        let mut d = Donations::new();
        for (t, p) in [(a, 5), (b, 9), (c, 7)] {
            d.add_thread(t, p).unwrap();
        }
        let mut pi = PiFutexes::new();
        let w = W(Cell::new(0));
        let key = (1, 0x1000);
        assert_eq!(
            pi.lock(&mut d, &w, key, a, |_| true, true, &mut |_| {}),
            Ok(Lock::Acquired)
        );
        assert_eq!(w.0.get(), a, "the word is the owner's id");
        assert_eq!(
            pi.lock(&mut d, &w, key, b, |_| true, true, &mut |_| {}),
            Ok(Lock::Blocked)
        );
        assert_eq!(w.0.get(), a | WAITERS);
        assert_eq!(
            pi.lock(&mut d, &w, key, c, |_| true, true, &mut |_| {}),
            Ok(Lock::Blocked)
        );
        // the best effective priority (b: 9) gets it, and c still waits
        assert_eq!(
            pi.unlock(&mut d, &w, key, a, &mut |_| {}),
            Ok(Unlock::Handed { to: b })
        );
        assert_eq!(w.0.get(), b | WAITERS);
        assert_eq!(pi.take_outcome(b), Some(Outcome::Granted));
        assert_eq!(
            pi.unlock(&mut d, &w, key, a, &mut |_| {}),
            Err(PiError::NotOwner),
            "the old owner no longer owns it"
        );
        // the owner dies with c queued: the word is poisoned, the owner bits are kept
        let (woken, _) = pi.owner_died(&mut d, b, |_| Some(w.0.get()));
        assert_eq!(woken.len(), 1);
        PiFutexes::poison(&w);
        assert_eq!(w.0.get(), b | OWNER_DIED, "owner kept, no WAITERS");
        assert_eq!(pi.take_outcome(c), Some(Outcome::Died));
        assert_eq!(
            pi.lock(&mut d, &w, key, a, |_| true, true, &mut |_| {}),
            Err(PiError::BadState)
        );
        // a free word: lock and unlock by the last id
        let w2 = W(Cell::new(0));
        assert_eq!(
            pi.lock(&mut d, &w2, (1, 0x2000), c, |_| true, true, &mut |_| {}),
            Ok(Lock::Acquired)
        );
        assert_eq!(
            pi.unlock(&mut d, &w2, (1, 0x2000), c, &mut |_| {}),
            Ok(Unlock::Free)
        );
        assert_eq!(w2.0.get(), 0);
    }
}

#[test]
fn the_classic_inversion_is_bounded() {
    // low owns it, high waits: low runs at high's priority until it unlocks; a mid-priority thread never outranks it meanwhile
    let mut d = Donations::new();
    let mut pi = PiFutexes::new();
    let w = W(Cell::new(0));
    d.add_thread(1, 5).unwrap(); // low
    d.add_thread(2, 20).unwrap(); // mid
    d.add_thread(3, 40).unwrap(); // high
    let key = (1, 0x1000);
    assert_eq!(
        pi.lock(&mut d, &w, key, 1, |_| true, true, &mut |_| {}),
        Ok(Lock::Acquired)
    );
    assert!(matches!(
        pi.lock(&mut d, &w, key, 3, |_| true, true, &mut |_| {}),
        Ok(Lock::Blocked)
    ));
    assert_eq!(
        d.eff(1),
        Some(40),
        "the owner runs at the waiter's priority"
    );
    assert!(
        d.eff(1) > d.eff(2),
        "so the mid-priority thread cannot hold it off"
    );
    assert!(matches!(
        pi.unlock(&mut d, &w, key, 1, &mut |_| {}),
        Ok(Unlock::Handed { to: 3, .. })
    ));
    assert_eq!(d.eff(1), Some(5), "the boost is gone with the hand-over");
}

#[test]
fn a_deadlock_is_refused_and_leaves_nothing_queued() {
    let mut d = Donations::new();
    let mut pi = PiFutexes::new();
    let (wa, wb) = (W(Cell::new(0)), W(Cell::new(0)));
    d.add_thread(1, 5).unwrap();
    d.add_thread(2, 6).unwrap();
    let (ka, kb) = ((1, 0x1000), (1, 0x2000));
    assert_eq!(
        pi.lock(&mut d, &wa, ka, 1, |_| true, true, &mut |_| {}),
        Ok(Lock::Acquired)
    );
    assert_eq!(
        pi.lock(&mut d, &wb, kb, 2, |_| true, true, &mut |_| {}),
        Ok(Lock::Acquired)
    );
    assert!(matches!(
        pi.lock(&mut d, &wb, kb, 1, |_| true, true, &mut |_| {}),
        Ok(Lock::Blocked)
    ));
    // 2 asking for 1's lock would close the cycle: BAD_STATE, no sleep
    assert_eq!(
        pi.lock(&mut d, &wa, ka, 2, |_| true, true, &mut |_| {}),
        Err(PiError::BadState)
    );
    assert!(!pi.still_waiting(2));
    d.audit().unwrap();
    pi.audit(&d).unwrap();
}

#[test]
fn a_dead_owner_that_no_one_handed_the_lock_on_poisons_it() {
    let mut d = Donations::new();
    let mut pi = PiFutexes::new();
    let w = W(Cell::new(0));
    d.add_thread(1, 5).unwrap();
    d.add_thread(2, 6).unwrap();
    w.0.set(1); // thread 1 locked it in user mode and exited without a kernel record
    assert_eq!(
        pi.lock(&mut d, &w, (1, 0), 2, |t| t != 1, true, &mut |_| {}),
        Err(PiError::BadState)
    );
    assert!(w.0.get() & OWNER_DIED != 0, "the word says the owner died");
    assert_eq!(
        pi.lock(&mut d, &w, (1, 0), 2, |_| true, true, &mut |_| {}),
        Err(PiError::BadState),
        "and stays poisoned"
    );
}

/// T335 slice D: a shared PI futex's lock holds the address space of the owner it read from the word before its locks. Under the bucket lock the word
/// may name another owner (a process rewrote it): `live` answers `Recheck`, and the lock changes nothing (no word, no record, no donation) and says which
/// owner to start again with.
#[test]
fn an_owner_the_caller_did_not_prepare_for_is_answered_recheck_with_nothing_changed() {
    let mut d = Donations::new();
    let mut pi = PiFutexes::new();
    let w = W(Cell::new(0));
    for t in 1..=3 {
        d.add_thread(t, 5).unwrap();
    }
    // thread 1 holds it with a waiter (thread 2), so there is a record and a donation to keep
    assert_eq!(
        pi.lock(&mut d, &w, (1, 0), 1, |_| true, true, &mut |_| {}),
        Ok(Lock::Acquired)
    );
    assert_eq!(
        pi.lock(&mut d, &w, (1, 0), 2, |_| true, true, &mut |_| {}),
        Ok(Lock::Blocked)
    );
    let word = w.0.get();
    // thread 3's call prepared for owner 7 (another process): the word names 1
    let r = pi.lock(
        &mut d,
        &w,
        (1, 0),
        3,
        |t| if t == 7 { Owner::Live } else { Owner::Recheck },
        true,
        &mut |_| {},
    );
    assert_eq!(r, Ok(Lock::Recheck(1)));
    assert_eq!(w.0.get(), word, "the word is as it was");
    assert!(!pi.still_waiting(3), "nothing was queued");
    d.audit().unwrap();
    pi.audit(&d).unwrap();
    // a poll is answered the same way
    assert_eq!(
        pi.lock(
            &mut d,
            &w,
            (1, 0),
            3,
            |_| Owner::Recheck,
            false,
            &mut |_| {}
        ),
        Ok(Lock::Recheck(1))
    );
    // and an owner that is gone is still poisoned, as before
    assert_eq!(
        pi.lock(&mut d, &w, (1, 0), 3, |_| Owner::Gone, true, &mut |_| {}),
        Err(PiError::BadState)
    );
    assert!(w.0.get() & OWNER_DIED != 0);
}
