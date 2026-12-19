//! The PI futex against an independent reference (L23, PF1, PF2): random lock, unlock, give-up and owner-death steps over a few threads and
//! futexes; the reference keeps the owner and the queue of each futex as plain lists and **recomputes every effective priority from the
//! blocked-on edges** after each step, and the real structure (`PiFutexes` over the donation graph, `kcore::donate`) must agree.
mod common;
use common::{Rng, SEEDS, STEPS};
use kcore::donate::{self, host::HostGraph};
use kcore::pifutex::{
    Lock, Outcome, Owner, PiError, PiFutexes, Unlock, Word, MAX_TID, OWNER_DIED, OWNER_MASK,
    WAITERS,
};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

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

fn apply(d: &HostGraph, r: &Reference, ctx: &str) {
    d.audit()
        .unwrap_or_else(|e| panic!("{ctx}: donations: {e}"));
    let want = r.effs();
    for t in 1..=THREADS {
        assert_eq!(donate::eff(d, t), Some(want[&t]), "{ctx}: thread {t}");
    }
}

#[test]
fn random_pi_futex_steps_agree_with_the_recompute_everything_reference() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut pi = PiFutexes::new();
        let mut d = HostGraph::new();
        let mut r = Reference::default();
        let words: Vec<W> = (0..KEYS).map(|_| W(Cell::new(0))).collect();
        // keys whose `WAITERS` bit the kernel is not responsible for: user code stored to the word outside the protocol, or a give-up that could not
        // find the word (T216 (1): the owner's next unlock falls to the kernel once). Forgotten when the word is free again.
        let mut loose: BTreeSet<u64> = BTreeSet::new();
        for t in 1..=THREADS {
            let b = rng.below(40) as u8;
            d.add(t, b);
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
                    let res = pi.lock(&d, &words[k as usize], key, t, |_| true, true, &mut |_| {});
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
                        loose.insert(k);
                    }
                }
                // a base priority changes (the graph recomputes what the donations make of it)
                7 => {
                    let b = 1 + rng.below(40) as u8;
                    r.base.insert(t, b);
                    donate::set_base(&d, t, b, &mut |_| {});
                }
                // a poll: a held lock is not waited for, nothing is queued, nothing donated
                8 if !blocked
                    && r.word_owner(k).is_some_and(|o| o != t)
                    && !r.dead.get(&k).copied().unwrap_or(false) =>
                {
                    let before = pi.len();
                    let res = pi.lock(&d, &words[k as usize], key, t, |_| true, false, &mut |_| {});
                    assert_eq!(res, Ok(Lock::WouldBlock), "{ctx}");
                    assert_eq!(pi.len(), before, "{ctx}: a poll queues nothing");
                }
                // the owner unlocks
                2 | 3 if r.word_owner(k) == Some(t) && !blocked => {
                    let res = pi.unlock(&d, &words[k as usize], key, t, &mut |_| {});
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
                    let res = pi.unlock(&d, &words[k as usize], key, t, &mut |_| {});
                    assert_eq!(res, Err(PiError::NotOwner), "{ctx}");
                }
                // a waiter gives up
                4 if blocked => {
                    let kk = r.blocked_on(t).unwrap();
                    let key = (1, 0x1000 + 4 * kk);
                    // (the word is found for the give-up, or not: the process is gone, the page is not there)
                    if rng.chance(85) {
                        pi.cancel(&d, t, Some(&words[kk as usize]), &mut |_| {});
                    } else {
                        pi.cancel(&d, t, None::<&W>, &mut |_| {});
                        loose.insert(kk);
                    }
                    let q = r.queue.get_mut(&kk).unwrap();
                    q.retain(|&w| w != t);
                    if q.is_empty() {
                        r.queue.remove(&kk);
                    }
                    assert!(!pi.still_waiting(t), "{ctx} {key:?}");
                }
                // an owner dies (it is not blocked: dead threads do not wait)
                5 if !blocked && r.owner.values().any(|&o| o == t) => {
                    // the futexes it owned that have waiters are found through its donors (the kernel's order, T218 (2)): one key at a time
                    assert_eq!(
                        donate::first_donor(&d, t).is_some(),
                        r.queue.iter().any(|(k, q)| !q.is_empty() && r.owner[k] == t),
                        "{ctx}: a thread has donors exactly when it owns a futex somebody waits for"
                    );
                    let mut poison_keys: Vec<u64> = Vec::new();
                    while let Some((donor, key)) = common::pi_donor(&d, t) {
                        let kcore::futex::Key::Private { addr, .. } = key else {
                            panic!("{ctx}: a private key");
                        };
                        let kk = (addr - 0x1000) / 4;
                        let word = Some(words[kk as usize].0.get());
                        if pi.owner_died_one(&d, (t, donor), key, word, &mut |_| {}) {
                            poison_keys.push(kk);
                        }
                    }
                    let mut want: Vec<u64> = Vec::new();
                    let mut want_poisoned: Vec<u64> = Vec::new();
                    for (kk, o) in r.owner.clone() {
                        if o != t {
                            continue;
                        }
                        if let Some(t2) = r.stale.remove(&kk) {
                            // the word names another thread now: the record is dissolved (the waiters end with `Died`), the word is not poisoned
                            let q = r.queue.remove(&kk).unwrap_or_default();
                            want.extend(q);
                            r.owner.insert(kk, t2);
                            continue;
                        }
                        if let Some(q) = r.queue.remove(&kk) {
                            want.extend(q);
                            // the word is poisoned: that futex is dead until a test resets it
                            want_poisoned.push(kk);
                            r.dead.insert(kk, true);
                            r.owner.remove(&kk);
                        } else {
                            // no waiters: no record, the dead owner's word stays (the next locker finds the owner dead): model it as free
                            words[kk as usize].0.set(0);
                            r.owner.remove(&kk);
                        }
                    }
                    poison_keys.sort();
                    assert_eq!(poison_keys, want_poisoned, "{ctx}: the futexes it poisons");
                    for &kk in &poison_keys {
                        PiFutexes::poison(&words[kk as usize], t);
                        assert!(words[kk as usize].0.get() & OWNER_DIED != 0, "{ctx}");
                    }
                    let mut got = Vec::new();
                    pi.drain_wake_into(|w| got.extend_from_slice(w));
                    got.sort();
                    want.sort();
                    assert_eq!(
                        got, want,
                        "{ctx}: exactly the waiters of its futexes are woken"
                    );
                    for w in &got {
                        assert_eq!(pi.take_outcome(*w), Some(Outcome::Died), "{ctx}");
                    }
                    // the dead thread leaves the graph and comes back as a new, idle one (ids are not reused in the kernel; here the model does)
                    donate::revoke(&d, t, &mut |_| {});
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
            // T216 (1), both directions: a futex with a waiter queued has `WAITERS` set (a lost wake otherwise: the owner's user-mode unlock would
            // succeed and nobody be handed the lock); one with none queued and a word the kernel answers for has it clear
            for kk in 0..KEYS {
                let word = words[kk as usize].0.get();
                if word == 0 {
                    loose.remove(&kk);
                }
                let queued = r.queue.get(&kk).is_some_and(|q| !q.is_empty());
                if queued && !r.stale.contains_key(&kk) {
                    assert!(
                        word & WAITERS != 0,
                        "{ctx}: key {kk} has a waiter and no WAITERS bit"
                    );
                }
                if !queued && !loose.contains(&kk) && word & OWNER_DIED == 0 {
                    assert!(
                        word & WAITERS == 0,
                        "{ctx}: key {kk} has no waiter and a WAITERS bit"
                    );
                }
            }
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
    for base in [MAX_TID - 2, 1 << 32, (1 << 32) - 1, 1 << 61] {
        let (a, b, c) = (base, base + 1, base + 2);
        let mut d = HostGraph::new();
        for (t, p) in [(a, 5), (b, 9), (c, 7)] {
            d.add(t, p);
        }
        let mut pi = PiFutexes::new();
        let w = W(Cell::new(0));
        let key = (1, 0x1000);
        assert_eq!(
            pi.lock(&d, &w, key, a, |_| true, true, &mut |_| {}),
            Ok(Lock::Acquired)
        );
        assert_eq!(w.0.get(), a, "the word is the owner's id");
        assert_eq!(
            pi.lock(&d, &w, key, b, |_| true, true, &mut |_| {}),
            Ok(Lock::Blocked)
        );
        assert_eq!(w.0.get(), a | WAITERS);
        assert_eq!(
            pi.lock(&d, &w, key, c, |_| true, true, &mut |_| {}),
            Ok(Lock::Blocked)
        );
        // the best effective priority (b: 9) gets it, and c still waits
        assert_eq!(
            pi.unlock(&d, &w, key, a, &mut |_| {}),
            Ok(Unlock::Handed { to: b })
        );
        assert_eq!(w.0.get(), b | WAITERS);
        assert_eq!(pi.take_outcome(b), Some(Outcome::Granted));
        assert_eq!(
            pi.unlock(&d, &w, key, a, &mut |_| {}),
            Err(PiError::NotOwner),
            "the old owner no longer owns it"
        );
        // the owner dies with c queued: the word is poisoned, the owner bits are kept
        let (donor, dkey) = common::pi_donor(&d, b).expect("c lends to b, for this futex");
        assert_eq!((donor, dkey), (c, key.into()));
        assert!(pi.owner_died_one(&d, (b, donor), dkey, Some(w.0.get()), &mut |_| {}));
        assert!(!donate::first_donor(&d, b).is_some(), "no donor is left");
        PiFutexes::poison(&w, b);
        assert_eq!(w.0.get(), b | OWNER_DIED, "owner kept, no WAITERS");
        assert_eq!(pi.take_outcome(c), Some(Outcome::Died));
        assert_eq!(
            pi.lock(&d, &w, key, a, |_| true, true, &mut |_| {}),
            Err(PiError::BadState)
        );
        // a free word: lock and unlock by the last id
        let w2 = W(Cell::new(0));
        assert_eq!(
            pi.lock(&d, &w2, (1, 0x2000), c, |_| true, true, &mut |_| {}),
            Ok(Lock::Acquired)
        );
        assert_eq!(
            pi.unlock(&d, &w2, (1, 0x2000), c, &mut |_| {}),
            Ok(Unlock::Free)
        );
        assert_eq!(w2.0.get(), 0);
    }
}

#[test]
fn the_classic_inversion_is_bounded() {
    // low owns it, high waits: low runs at high's priority until it unlocks; a mid-priority thread never outranks it meanwhile
    let mut d = HostGraph::new();
    let mut pi = PiFutexes::new();
    let w = W(Cell::new(0));
    d.add(1, 5); // low
    d.add(2, 20); // mid
    d.add(3, 40); // high
    let key = (1, 0x1000);
    assert_eq!(
        pi.lock(&d, &w, key, 1, |_| true, true, &mut |_| {}),
        Ok(Lock::Acquired)
    );
    assert!(matches!(
        pi.lock(&d, &w, key, 3, |_| true, true, &mut |_| {}),
        Ok(Lock::Blocked)
    ));
    assert_eq!(
        donate::eff(&d, 1),
        Some(40),
        "the owner runs at the waiter's priority"
    );
    assert!(
        donate::eff(&d, 1) > donate::eff(&d, 2),
        "so the mid-priority thread cannot hold it off"
    );
    assert!(matches!(
        pi.unlock(&d, &w, key, 1, &mut |_| {}),
        Ok(Unlock::Handed { to: 3, .. })
    ));
    assert_eq!(
        donate::eff(&d, 1),
        Some(5),
        "the boost is gone with the hand-over"
    );
}

#[test]
fn a_deadlock_is_refused_and_leaves_nothing_queued() {
    let mut d = HostGraph::new();
    let mut pi = PiFutexes::new();
    let (wa, wb) = (W(Cell::new(0)), W(Cell::new(0)));
    d.add(1, 5);
    d.add(2, 6);
    let (ka, kb) = ((1, 0x1000), (1, 0x2000));
    assert_eq!(
        pi.lock(&d, &wa, ka, 1, |_| true, true, &mut |_| {}),
        Ok(Lock::Acquired)
    );
    assert_eq!(
        pi.lock(&d, &wb, kb, 2, |_| true, true, &mut |_| {}),
        Ok(Lock::Acquired)
    );
    assert!(matches!(
        pi.lock(&d, &wb, kb, 1, |_| true, true, &mut |_| {}),
        Ok(Lock::Blocked)
    ));
    // 2 asking for 1's lock would close the cycle: BAD_STATE, no sleep
    assert_eq!(
        pi.lock(&d, &wa, ka, 2, |_| true, true, &mut |_| {}),
        Err(PiError::BadState)
    );
    assert!(!pi.still_waiting(2));
    d.audit().unwrap();
    pi.audit(&d).unwrap();
}

#[test]
fn a_dead_owner_that_no_one_handed_the_lock_on_poisons_it() {
    let mut d = HostGraph::new();
    let mut pi = PiFutexes::new();
    let w = W(Cell::new(0));
    d.add(1, 5);
    d.add(2, 6);
    w.0.set(1); // thread 1 locked it in user mode and exited without a kernel record
    assert_eq!(
        pi.lock(&d, &w, (1, 0), 2, |t| t != 1, true, &mut |_| {}),
        Err(PiError::BadState)
    );
    assert!(w.0.get() & OWNER_DIED != 0, "the word says the owner died");
    assert_eq!(
        pi.lock(&d, &w, (1, 0), 2, |_| true, true, &mut |_| {}),
        Err(PiError::BadState),
        "and stays poisoned"
    );
}

/// OLF2: with no lock between them, the owner can end between a locker's look at it and the edge the locker makes to it: the edge is refused (the owner is
/// leaving), and the word is poisoned as the look would have done.
#[test]
fn an_owner_that_ends_between_the_look_and_the_edge_poisons_the_word() {
    let mut d = HostGraph::new();
    let mut pi = PiFutexes::new();
    let w = W(Cell::new(0));
    d.add(1, 5);
    d.add(2, 6);
    w.0.set(1);
    donate::leaving(&d, 1);
    let looks = Cell::new(0);
    let live = |_| {
        looks.set(looks.get() + 1);
        looks.get() == 1
    };
    assert_eq!(
        pi.lock(&d, &w, (1, 0), 2, live, true, &mut |_| {}),
        Err(PiError::BadState)
    );
    assert!(w.0.get() & OWNER_DIED != 0, "the word says the owner died");
    assert!(!pi.still_waiting(2));
    d.audit().unwrap();
    pi.audit(&d).unwrap();
}

/// OLF2: the owner's end reads the word, ends its record under the bucket's lock, and marks the word after letting that lock go. A locker with no
/// lock in common with it can meanwhile find the owner gone, poison the word, and take the word over in user mode (the robust lock): the late mark
/// leaves it alone.
#[test]
fn a_dead_owner_s_late_poison_leaves_a_word_another_thread_has_taken_over() {
    let mut d = HostGraph::new();
    let mut pi = PiFutexes::new();
    let w = W(Cell::new(0));
    d.add(1, 5);
    d.add(2, 6);
    w.0.set(1 | WAITERS);
    assert_eq!(
        pi.lock(&d, &w, (1, 0), 2, |t| t != 1, true, &mut |_| {}),
        Err(PiError::BadState)
    );
    assert_eq!(w.0.get(), 1 | OWNER_DIED, "the locker poisoned it");
    PiFutexes::poison(&w, 1);
    assert_eq!(w.0.get(), 1 | OWNER_DIED, "a poisoned word keeps its state");
    w.0.set(2); // thread 2's user-mode robust lock takes it over
    PiFutexes::poison(&w, 1);
    assert_eq!(w.0.get(), 2, "the word is thread 2's now");
}

/// NR7 (F5): the owner of a shared PI futex is asked of the VMO's list of mappings, so a word that names an owner in a third process is just an owner: the
/// lock accepts it (a live one is waited for and lent a priority), with no recheck and nothing refused; and one in a process that does not map the word
/// writable is BAD_STATE, the word poisoned. (`pi_shared_owner.rs` drives this over real mappings.)
#[test]
fn an_owner_in_a_third_process_that_maps_the_word_writable_is_accepted_with_no_recheck() {
    let mut d = HostGraph::new();
    let mut pi = PiFutexes::new();
    let w = W(Cell::new(0));
    for t in 1..=3 {
        d.add(t, 5);
    }
    // thread 1 holds it with a waiter (thread 2), so there is a record and a donation to keep
    assert_eq!(
        pi.lock(&d, &w, (1, 0), 1, |_| true, true, &mut |_| {}),
        Ok(Lock::Acquired)
    );
    assert_eq!(
        pi.lock(&d, &w, (1, 0), 2, |_| true, true, &mut |_| {}),
        Ok(Lock::Blocked)
    );
    // thread 3 is in a third process: the word names 1, a live owner that maps the word writable, so it queues behind it and lends to it
    let r = pi.lock(&d, &w, (1, 0), 3, |_| Owner::Live, true, &mut |_| {});
    assert_eq!(r, Ok(Lock::Blocked));
    assert!(pi.still_waiting(3));
    assert_eq!(donate::target(&d, 3), Some(1), "and lends to the owner");
    d.audit().unwrap();
    pi.audit(&d).unwrap();
    // a poll that finds it held says so, with nothing queued
    assert_eq!(
        pi.lock(
            &d,
            &W(Cell::new(1)),
            (1, 4),
            3,
            |_| Owner::Live,
            false,
            &mut |_| {}
        ),
        Ok(Lock::WouldBlock)
    );
    // an owner in a process that does not map the word writable is poisoned, as before
    let x = W(Cell::new(1));
    assert_eq!(
        pi.lock(&d, &x, (1, 8), 3, |_| Owner::Gone, true, &mut |_| {}),
        Err(PiError::BadState)
    );
    assert!(x.0.get() & OWNER_DIED != 0);
}

/// T218 (1): an unlock with `n` waiters does work linear in `n`, whatever `n` is (a walk of the donors for each waiter would be quadratic). A count of the node locks taken (`HostGraph::takes`), not a clock.
#[test]
fn an_unlock_with_n_waiters_does_work_linear_in_n() {
    let mut per_waiter = Vec::new();
    for n in [64u64, 256, 1024] {
        let mut d = HostGraph::new();
        let mut pi = PiFutexes::new();
        let w = W(Cell::new(0));
        let key = (1, 0x1000);
        d.add(1, 5);
        for t in 2..=n + 1 {
            d.add(t, (t % 40) as u8);
        }
        assert_eq!(
            pi.lock(&d, &w, key, 1, |_| true, true, &mut |_| {}),
            Ok(Lock::Acquired)
        );
        for t in 2..=n + 1 {
            assert!(matches!(
                pi.lock(&d, &w, key, t, |_| true, true, &mut |_| {}),
                Ok(Lock::Blocked)
            ));
        }
        let before = d.takes();
        let r = pi.unlock(&d, &w, key, 1, &mut |_| {});
        let work = d.takes() - before;
        assert!(matches!(r, Ok(Unlock::Handed { .. })));
        d.audit().unwrap();
        pi.audit(&d).unwrap();
        per_waiter.push((n, work, work as f64 / n as f64));
    }
    for &(n, work, per) in &per_waiter {
        assert!(
            per <= 8.0,
            "{n} waiters: {work} node locks taken ({per:.1} each): not linear"
        );
    }
}

/// T218 (3): a word that another hart changes under every compare-and-swap. `lock` and `unlock` give up after `SETTLE_TRIES` looks with
/// `Unsettled`, before anything is queued, handed over or changed; `poison` returns.
struct Churn {
    word: Cell<u64>,
    loads: Cell<usize>,
}

impl Churn {
    fn new(word: u64) -> Churn {
        Churn {
            word: Cell::new(word),
            loads: Cell::new(0),
        }
    }
}

impl Word for Churn {
    fn load(&self) -> u64 {
        self.loads.set(self.loads.get() + 1);
        self.word.get()
    }
    fn cas(&self, _old: u64, _new: u64) -> Result<u64, u64> {
        // (the other hart's store wins every time: the word is the same, the compare-and-swap still fails)
        Err(self.word.get())
    }
}

#[test]
fn a_word_that_will_not_settle_ends_lock_unlock_and_poison_with_nothing_changed() {
    use kcore::pifutex::SETTLE_TRIES;
    let mut d = HostGraph::new();
    for t in 1..=3 {
        d.add(t, 5);
    }
    let mut pi = PiFutexes::new();
    let key = (1, 0x1000);
    // a free word: the compare-and-swap of 0 to the caller's id never succeeds
    let free = Churn::new(0);
    assert_eq!(
        pi.lock(&d, &free, key, 1, |_| true, true, &mut |_| {}),
        Err(PiError::Unsettled)
    );
    assert_eq!(free.loads.get(), SETTLE_TRIES, "bounded looks");
    // a held word with no WAITERS bit: setting it never succeeds, so nothing is queued
    let held = Churn::new(2);
    assert_eq!(
        pi.lock(&d, &held, key, 1, |_| true, true, &mut |_| {}),
        Err(PiError::Unsettled)
    );
    assert_eq!(held.word.get(), 2, "the word is as it was");
    assert!(!pi.still_waiting(1) && pi.is_empty(), "nothing queued");
    assert_eq!(donate::target(&d, 1), None, "nothing donated");
    // the owner's unlock: the word never lets go
    let own = Churn::new(2);
    assert_eq!(
        pi.unlock(&d, &own, key, 2, &mut |_| {}),
        Err(PiError::Unsettled)
    );
    assert!(pi.is_empty());
    assert_eq!(own.loads.get(), SETTLE_TRIES, "bounded looks");
    // and with a waiter queued: nothing is handed over, the queue and the graph are as they were
    let w = W(Cell::new(0));
    assert_eq!(
        pi.lock(&d, &w, key, 2, |_| true, true, &mut |_| {}),
        Ok(Lock::Acquired)
    );
    assert!(matches!(
        pi.lock(&d, &w, key, 3, |_| true, true, &mut |_| {}),
        Ok(Lock::Blocked)
    ));
    let held_by_2 = Churn::new(2 | WAITERS);
    assert_eq!(
        pi.unlock(&d, &held_by_2, key, 2, &mut |_| {}),
        Err(PiError::Unsettled)
    );
    assert_eq!(held_by_2.loads.get(), SETTLE_TRIES, "bounded looks");
    assert!(pi.still_waiting(3), "the waiter is still queued");
    assert_eq!(
        donate::target(&d, 3),
        Some(2),
        "and still lends to the owner"
    );
    d.audit().unwrap();
    pi.audit(&d).unwrap();
    // poison returns after its bounded tries
    let p = Churn::new(2 | WAITERS);
    PiFutexes::poison(&p, 2);
    assert_eq!(p.loads.get(), SETTLE_TRIES);
}

/// T216 (1) on the refusal path: a lock that sets `WAITERS` and is then refused (it would close a cycle) leaves the bit clear when nobody is queued.
#[test]
fn a_refused_wait_leaves_no_waiters_bit() {
    let mut d = HostGraph::new();
    let mut pi = PiFutexes::new();
    let (wa, wb) = (W(Cell::new(0)), W(Cell::new(0)));
    d.add(1, 5);
    d.add(2, 6);
    let (ka, kb) = ((1, 0x1000), (1, 0x2000));
    pi.lock(&d, &wa, ka, 1, |_| true, true, &mut |_| {})
        .unwrap();
    pi.lock(&d, &wb, kb, 2, |_| true, true, &mut |_| {})
        .unwrap();
    assert!(matches!(
        pi.lock(&d, &wb, kb, 1, |_| true, true, &mut |_| {}),
        Ok(Lock::Blocked)
    ));
    // thread 2 asking for 1's lock would close the cycle: refused, and thread 1's lock keeps the bit it had (nobody is queued on it)
    assert_eq!(
        pi.lock(&d, &wa, ka, 2, |_| true, true, &mut |_| {}),
        Err(PiError::BadState)
    );
    assert_eq!(wa.0.get(), 1, "no waiter queued on it, no WAITERS bit");
    assert_eq!(
        wb.0.get(),
        2 | WAITERS,
        "the queued waiter's futex keeps it"
    );
}
