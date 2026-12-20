//! The PI futex against an independent reference (L23, PF1, PF2): random lock, unlock, give-up and owner-death steps over a few threads and
//! futexes; the reference keeps the owner and the queue of each futex as plain lists and **recomputes every effective priority from the
//! blocked-on edges** after each step, and the real structure (`PiFutexes` over the donation graph, `kcore::donate`) must agree.
mod common;
#[path = "common/noalloc.rs"]
mod noalloc;
#[path = "common/pirig.rs"]
mod pirig;
use common::{Rng, SEEDS, STEPS};
use kcore::donate;
use pirig::Rig;

#[global_allocator]
static ALLOC: noalloc::Guarded = noalloc::Guarded;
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
    /// NR10: the priority each queued waiter is filed at, and the number of its filing (the queue is in priority order and, among equals, in the order of the
    /// filings: the waiter picked is the best effective priority, and the lowest number among those).
    filed: BTreeMap<u64, u8>,
    seq: BTreeMap<u64, u64>,
    next_seq: u64,
}

impl Reference {
    /// `t` is filed at `eff` now.
    fn file(&mut self, t: u64, eff: u8) {
        self.filed.insert(t, eff);
        self.seq.insert(t, self.next_seq);
        self.next_seq += 1;
    }
    /// The marked waiters file themselves again, in thread order: those whose effective priority is not the one they are filed at. (The marks are a superset of
    /// these, and a node marked whose priority came back to what it is filed at stays where it is.)
    fn refile_all(&mut self) {
        let eff = self.effs();
        for t in 1..=THREADS {
            if self.blocked_on(t).is_some() && self.filed[&t] != eff[&t] {
                self.file(t, eff[&t]);
            }
        }
    }
    /// What an unlock of `k` does first (`PiFutexes::refile_stale`): the waiters of `k` whose priority is not the one they are filed at are filed again, the first
    /// of the ring each time (the ring is in order of filed priority, highest first, and filing among equals), until none is.
    fn refile_key(&mut self, k: u64) {
        loop {
            let eff = self.effs();
            let Some(q) = self.queue.get(&k) else { return };
            let first = q
                .iter()
                .copied()
                .filter(|w| self.filed[w] != eff[w])
                .min_by_key(|w| (std::cmp::Reverse(self.filed[w]), self.seq[w]));
            match first {
                Some(w) => self.file(w, eff[&w]),
                None => return,
            }
        }
    }
    /// The waiter of `k` the unlock hands the lock to: the best effective priority, the earliest filing among equals.
    fn pick(&self, k: u64) -> u64 {
        let eff = self.effs();
        *self.queue[&k]
            .iter()
            .max_by_key(|w| (eff[w], std::cmp::Reverse(self.seq[w])))
            .unwrap()
    }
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

fn apply(rig: &Rig, r: &Reference, ctx: &str) {
    rig.d
        .audit()
        .unwrap_or_else(|e| panic!("{ctx}: donations: {e}"));
    let want = r.effs();
    for t in 1..=THREADS {
        assert_eq!(rig.eff(t), Some(want[&t]), "{ctx}: thread {t}");
    }
}

#[test]
fn random_pi_futex_steps_agree_with_the_recompute_everything_reference() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut rig = Rig::new(&[]);
        let mut r = Reference::default();
        let words: Vec<W> = (0..KEYS).map(|_| W(Cell::new(0))).collect();
        // keys whose `WAITERS` bit the kernel is not responsible for: user code stored to the word outside the protocol, or a give-up that could not
        // find the word (T216 (1): the owner's next unlock falls to the kernel once). Forgotten when the word is free again.
        let mut loose: BTreeSet<u64> = BTreeSet::new();
        for t in 1..=THREADS {
            let b = rng.below(40) as u8;
            rig.add(t, b);
            r.base.insert(t, b);
        }
        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            let t = 1 + rng.below(THREADS);
            let k = rng.below(KEYS);
            let key = (1, 0x1000 + 4 * k);
            let blocked = r.blocked_on(t).is_some();
            match rng.below(10) {
                // a runnable thread locks
                0 | 1 if !blocked => {
                    let res = rig.lock(&words[k as usize], key, t, |_| true, true);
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
                                // filed at the effective priority it has now (the waiters the stale record ended are gone from the queues)
                                let e = r.effs()[&t];
                                r.queue.entry(k).or_default().push(t);
                                r.file(t, e);
                            }
                        }
                    }
                    for w in &ended {
                        assert_eq!(rig.take_outcome(*w), Some(Outcome::Died), "{ctx}");
                    }
                    let mut got = rig.take_woken();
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
                // a base priority changes (the graph recomputes what the donations make of it): the waiters it moves are marked
                7 => {
                    let b = 1 + rng.below(40) as u8;
                    r.base.insert(t, b);
                    rig.set_base(t, b);
                }
                // a poll: a held lock is not waited for, nothing is queued, nothing donated
                8 if !blocked
                    && r.word_owner(k).is_some_and(|o| o != t)
                    && !r.dead.get(&k).copied().unwrap_or(false) =>
                {
                    let before = rig.len();
                    let res = rig.lock(&words[k as usize], key, t, |_| true, false);
                    assert_eq!(res, Ok(Lock::WouldBlock), "{ctx}");
                    assert_eq!(rig.len(), before, "{ctx}: a poll queues nothing");
                }
                // the marked waiters run and file themselves again (also done by an unlock, before it picks)
                9 => {
                    rig.refile_marked();
                    r.refile_all();
                }
                // the owner unlocks
                2 | 3 if r.word_owner(k) == Some(t) && !blocked => {
                    // (the unlock files the waiters of its key whose priorities moved and that have not run since, and the reference with it)
                    r.refile_key(k);
                    let res = rig.unlock(&words[k as usize], key, t);
                    let mut ended: Vec<u64> = Vec::new();
                    if r.stale.remove(&k).is_some() {
                        // the record was stale: its waiters end with `Died` and the unlock frees the word
                        ended = r.queue.remove(&k).unwrap_or_default();
                        r.owner.insert(k, t);
                        for w in &ended {
                            assert_eq!(rig.take_outcome(*w), Some(Outcome::Died), "{ctx}");
                        }
                        let mut got = rig.take_woken();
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
                        // PF2: the waiter with the best effective priority now, the earliest filing among equals (recomputed from the edges)
                        let first = r.pick(k);
                        r.queue.get_mut(&k).unwrap().retain(|&w| w != first);
                        match res {
                            Ok(Unlock::Handed { to, .. }) => {
                                assert_eq!(to, first, "{ctx}: PF2, the head gets it");
                                assert_eq!(
                                    rig.take_outcome(first),
                                    Some(Outcome::Granted),
                                    "{ctx}"
                                );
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
                    let res = rig.unlock(&words[k as usize], key, t);
                    assert_eq!(res, Err(PiError::NotOwner), "{ctx}");
                    // (it found it was not the owner before it filed anything)
                }
                // a waiter gives up
                4 if blocked => {
                    let kk = r.blocked_on(t).unwrap();
                    let key = (1, 0x1000 + 4 * kk);
                    // (the word is found for the give-up, or not: the process is gone, the page is not there)
                    if rng.chance(85) {
                        rig.cancel(t, Some(&words[kk as usize]));
                    } else {
                        rig.cancel(t, None::<&W>);
                        loose.insert(kk);
                    }
                    let q = r.queue.get_mut(&kk).unwrap();
                    q.retain(|&w| w != t);
                    if q.is_empty() {
                        r.queue.remove(&kk);
                    }
                    assert!(!rig.still_waiting(t), "{ctx} {key:?}");
                }
                // an owner dies (it is not blocked: dead threads do not wait)
                5 if !blocked && r.owner.values().any(|&o| o == t) => {
                    // the futexes it owned that have waiters are found through its donors (the kernel's order, T218 (2)): one key at a time
                    assert_eq!(
                        donate::first_donor(&rig.d, t).is_some(),
                        r.queue.iter().any(|(k, q)| !q.is_empty() && r.owner[k] == t),
                        "{ctx}: a thread has donors exactly when it owns a futex somebody waits for"
                    );
                    let mut poison_keys: Vec<u64> = Vec::new();
                    while let Some((donor, key)) = common::pi_donor(&rig.d, t) {
                        let kcore::futex::Key::Private { addr, .. } = key else {
                            panic!("{ctx}: a private key");
                        };
                        let kk = (addr - 0x1000) / 4;
                        let word = Some(words[kk as usize].0.get());
                        if rig.owner_died_one((t, donor), key, word) {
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
                    let mut got = rig.take_woken();
                    got.sort();
                    want.sort();
                    assert_eq!(
                        got, want,
                        "{ctx}: exactly the waiters of its futexes are woken"
                    );
                    for w in &got {
                        assert_eq!(rig.take_outcome(*w), Some(Outcome::Died), "{ctx}");
                    }
                    // the dead thread leaves the graph and comes back as a new, idle one (ids are not reused in the kernel; here the model does)
                    rig.revoke(t);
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
            apply(&rig, &r, &ctx);
            rig.audit().unwrap_or_else(|e| panic!("{ctx}: {e}"));
            // every queued waiter is filed where the reference says (a change of priority that did not mark its waiter would leave it filed at the old one
            // after the filing again)
            for w in 1..=THREADS {
                if r.blocked_on(w).is_some() {
                    assert_eq!(
                        rig.node(w).filed_prio(),
                        r.filed[&w],
                        "{ctx}: thread {w} is filed"
                    );
                    assert!(rig.still_waiting(w), "{ctx}");
                }
            }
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
            assert_eq!(rig.len(), queued, "{ctx}");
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
        let mut rig = Rig::new(&[(a, 5), (b, 9), (c, 7)]);
        let w = W(Cell::new(0));
        let key = (1, 0x1000);
        assert_eq!(rig.lock_wait(&w, key, a), Ok(Lock::Acquired));
        assert_eq!(w.0.get(), a, "the word is the owner's id");
        assert_eq!(rig.lock_wait(&w, key, b), Ok(Lock::Blocked));
        assert_eq!(w.0.get(), a | WAITERS);
        assert_eq!(rig.lock_wait(&w, key, c), Ok(Lock::Blocked));
        // the best effective priority (b: 9) gets it, and c still waits
        assert_eq!(rig.unlock(&w, key, a), Ok(Unlock::Handed { to: b }));
        assert_eq!(w.0.get(), b | WAITERS);
        assert_eq!(rig.take_outcome(b), Some(Outcome::Granted));
        assert_eq!(
            rig.unlock(&w, key, a),
            Err(PiError::NotOwner),
            "the old owner no longer owns it"
        );
        // the owner dies with c queued: the word is poisoned, the owner bits are kept
        let (donor, dkey) = common::pi_donor(&rig.d, b).expect("c lends to b, for this futex");
        assert_eq!((donor, dkey), (c, key.into()));
        assert!(rig.owner_died_one((b, donor), dkey, Some(w.0.get())));
        assert!(donate::first_donor(&rig.d, b).is_none(), "no donor is left");
        PiFutexes::poison(&w, b);
        assert_eq!(w.0.get(), b | OWNER_DIED, "owner kept, no WAITERS");
        assert_eq!(rig.take_outcome(c), Some(Outcome::Died));
        assert_eq!(rig.lock_wait(&w, key, a), Err(PiError::BadState));
        // a free word: lock and unlock by the last id
        let w2 = W(Cell::new(0));
        assert_eq!(rig.lock_wait(&w2, (1, 0x2000), c), Ok(Lock::Acquired));
        assert_eq!(rig.unlock(&w2, (1, 0x2000), c), Ok(Unlock::Free));
        assert_eq!(w2.0.get(), 0);
    }
}

#[test]
fn the_classic_inversion_is_bounded() {
    // low owns it, high waits: low runs at high's priority until it unlocks; a mid-priority thread never outranks it meanwhile
    // low, mid, high
    let mut rig = Rig::new(&[(1, 5), (2, 20), (3, 40)]);
    let w = W(Cell::new(0));
    let key = (1, 0x1000);
    assert_eq!(rig.lock_wait(&w, key, 1), Ok(Lock::Acquired));
    assert!(matches!(rig.lock_wait(&w, key, 3), Ok(Lock::Blocked)));
    assert_eq!(
        rig.eff(1),
        Some(40),
        "the owner runs at the waiter's priority"
    );
    assert!(
        rig.eff(1) > rig.eff(2),
        "so the mid-priority thread cannot hold it off"
    );
    assert!(matches!(
        rig.unlock(&w, key, 1),
        Ok(Unlock::Handed { to: 3, .. })
    ));
    assert_eq!(rig.eff(1), Some(5), "the boost is gone with the hand-over");
}

#[test]
fn a_deadlock_is_refused_and_leaves_nothing_queued() {
    let mut rig = Rig::new(&[(1, 5), (2, 6)]);
    let (wa, wb) = (W(Cell::new(0)), W(Cell::new(0)));
    let (ka, kb) = ((1, 0x1000), (1, 0x2000));
    assert_eq!(rig.lock_wait(&wa, ka, 1), Ok(Lock::Acquired));
    assert_eq!(rig.lock_wait(&wb, kb, 2), Ok(Lock::Acquired));
    assert!(matches!(rig.lock_wait(&wb, kb, 1), Ok(Lock::Blocked)));
    // 2 asking for 1's lock would close the cycle: BAD_STATE, no sleep
    assert_eq!(rig.lock_wait(&wa, ka, 2), Err(PiError::BadState));
    assert!(!rig.still_waiting(2));
    rig.audit().unwrap();
}

#[test]
fn a_dead_owner_that_no_one_handed_the_lock_on_poisons_it() {
    let mut rig = Rig::new(&[(1, 5), (2, 6)]);
    let w = W(Cell::new(0));
    w.0.set(1); // thread 1 locked it in user mode and exited without a kernel record
    assert_eq!(
        rig.lock(&w, (1, 0), 2, |t| t != 1, true),
        Err(PiError::BadState)
    );
    assert!(w.0.get() & OWNER_DIED != 0, "the word says the owner died");
    assert_eq!(
        rig.lock_wait(&w, (1, 0), 2),
        Err(PiError::BadState),
        "and stays poisoned"
    );
}

/// OLF2: with no lock between them, the owner can end between a locker's look at it and the edge the locker makes to it: the edge is refused (the owner is
/// leaving), and the word is poisoned as the look would have done.
#[test]
fn an_owner_that_ends_between_the_look_and_the_edge_poisons_the_word() {
    let mut rig = Rig::new(&[(1, 5), (2, 6)]);
    let w = W(Cell::new(0));
    w.0.set(1);
    donate::leaving(&rig.d, 1);
    let looks = Cell::new(0);
    let live = |_| {
        looks.set(looks.get() + 1);
        looks.get() == 1
    };
    assert_eq!(rig.lock(&w, (1, 0), 2, live, true), Err(PiError::BadState));
    assert!(w.0.get() & OWNER_DIED != 0, "the word says the owner died");
    assert!(!rig.still_waiting(2));
    rig.audit().unwrap();
}

/// OLF2: the owner's end reads the word, ends its record under the bucket's lock, and marks the word after letting that lock go. A locker with no
/// lock in common with it can meanwhile find the owner gone, poison the word, and take the word over in user mode (the robust lock): the late mark
/// leaves it alone.
#[test]
fn a_dead_owner_s_late_poison_leaves_a_word_another_thread_has_taken_over() {
    let mut rig = Rig::new(&[(1, 5), (2, 6)]);
    let w = W(Cell::new(0));
    w.0.set(1 | WAITERS);
    assert_eq!(
        rig.lock(&w, (1, 0), 2, |t| t != 1, true),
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
    let mut rig = Rig::new(&[(1, 5), (2, 5), (3, 5)]);
    let w = W(Cell::new(0));
    // thread 1 holds it with a waiter (thread 2), so there is a record and a donation to keep
    assert_eq!(rig.lock_wait(&w, (1, 0), 1), Ok(Lock::Acquired));
    assert_eq!(rig.lock_wait(&w, (1, 0), 2), Ok(Lock::Blocked));
    // thread 3 is in a third process: the word names 1, a live owner that maps the word writable, so it queues behind it and lends to it
    let r = rig.lock(&w, (1, 0), 3, |_| Owner::Live, true);
    assert_eq!(r, Ok(Lock::Blocked));
    assert!(rig.still_waiting(3));
    assert_eq!(donate::target(&rig.d, 3), Some(1), "and lends to the owner");
    rig.audit().unwrap();
    // a poll that finds it held says so, with nothing queued
    assert_eq!(
        rig.lock(&W(Cell::new(1)), (1, 4), 3, |_| Owner::Live, false),
        Ok(Lock::WouldBlock)
    );
    // an owner in a process that does not map the word writable is poisoned, as before
    let x = W(Cell::new(1));
    assert_eq!(
        rig.lock(&x, (1, 8), 3, |_| Owner::Gone, true),
        Err(PiError::BadState)
    );
    assert!(x.0.get() & OWNER_DIED != 0);
}

/// T218 (1): an unlock with `n` waiters does work linear in `n`, whatever `n` is (a walk of the donors for each waiter would be quadratic). A count of the node locks taken (`HostGraph::takes`), not a clock.
#[test]
fn an_unlock_with_n_waiters_does_work_linear_in_n() {
    let mut per_waiter = Vec::new();
    for n in [64u64, 256, 1024] {
        let mut rig = Rig::new(&[(1, 5)]);
        let w = W(Cell::new(0));
        let key = (1, 0x1000);
        for t in 2..=n + 1 {
            rig.add(t, (t % 40) as u8);
        }
        assert_eq!(rig.lock_wait(&w, key, 1), Ok(Lock::Acquired));
        for t in 2..=n + 1 {
            assert!(matches!(rig.lock_wait(&w, key, t), Ok(Lock::Blocked)));
        }
        let before = rig.d.takes();
        let r = rig.unlock(&w, key, 1);
        let work = rig.d.takes() - before;
        assert!(matches!(r, Ok(Unlock::Handed { .. })));
        rig.audit().unwrap();
        per_waiter.push((n, work, work as f64 / n as f64));
    }
    for &(n, work, per) in &per_waiter {
        assert!(
            per <= 8.0,
            "{n} waiters: {work} node locks taken ({per:.1} each): not linear"
        );
    }
}

/// NR10: filing a waiter, picking the best one at an unlock, and a waiter leaving cost nothing in the number of waiters: a count of the looks at nodes
/// (`pirig::Counted`, the table's only way to a node), the same at 16 waiters and at 2048. Filing costs the levels of the lock's waiters (here one, then
/// two); the hand-off's retargeting walks every waiter once, which is the linear part and nothing else is.
#[test]
fn filing_and_leaving_and_the_pick_cost_nothing_in_the_number_of_waiters() {
    let mut filing = Vec::new();
    let mut leaving = Vec::new();
    let mut handoff = Vec::new();
    for n in [16u64, 128, 2048] {
        let mut rig = Rig::new(&[(1, 5)]);
        let w = W(Cell::new(0));
        let key = (1, 0x1000);
        for t in 2..=n + 3 {
            rig.add(t, 10);
        }
        assert_eq!(rig.lock_wait(&w, key, 1), Ok(Lock::Acquired));
        for t in 2..=n + 1 {
            assert!(matches!(rig.lock_wait(&w, key, t), Ok(Lock::Blocked)));
        }
        // one more waiter of the same priority joins the level, and one of a higher priority starts a level
        let at = rig.touches.get();
        assert!(matches!(rig.lock_wait(&w, key, n + 2), Ok(Lock::Blocked)));
        let same = rig.touches.get() - at;
        rig.set_base(n + 3, 30);
        let at = rig.touches.get();
        assert!(matches!(rig.lock_wait(&w, key, n + 3), Ok(Lock::Blocked)));
        let higher = rig.touches.get() - at;
        filing.push((n, same, higher));
        // a waiter in the middle of the queue gives up, and so does the head (the best one: the higher level's)
        let at = rig.touches.get();
        rig.cancel(n / 2 + 2, Some(&w));
        let middle = rig.touches.get() - at;
        let at = rig.touches.get();
        rig.cancel(n + 3, Some(&w));
        let head = rig.touches.get() - at;
        leaving.push((n, middle, head));
        rig.audit().unwrap();
        // the unlock hands the lock to the best waiter: the walk is the retargeting of the others, one look each, and nothing besides
        let at = rig.touches.get();
        assert!(matches!(rig.unlock(&w, key, 1), Ok(Unlock::Handed { .. })));
        let all = rig.touches.get() - at;
        handoff.push((n, all));
        rig.audit().unwrap();
    }
    // (the same number of looks at 16 waiters as at 2048, and few)
    let (f0, l0, h0) = (filing[0], leaving[0], handoff[0]);
    for &(n, same, higher) in &filing {
        assert_eq!(
            (same, higher),
            (f0.1, f0.2),
            "{n} waiters: filing looked at more nodes than with {}",
            f0.0
        );
        assert!(
            same <= 16 && higher <= 16,
            "{n} waiters: filing took {same} and {higher} looks"
        );
    }
    for &(n, middle, head) in &leaving {
        assert_eq!(
            (middle, head),
            (l0.1, l0.2),
            "{n} waiters: leaving looked at more nodes than with {}",
            l0.0
        );
        assert!(
            middle <= 16 && head <= 16,
            "{n} waiters: leaving took {middle} and {head} looks"
        );
    }
    for &(n, all) in &handoff {
        // (one look for each waiter that is retargeted, two for each in the walk for waiters that have not filed themselves again, and the same few besides,
        // whatever the number)
        assert_eq!(
            all - 3 * n as usize,
            h0.1 - 3 * h0.0 as usize,
            "{n} waiters: the unlock took {all} looks: more than three for each waiter and a constant"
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
    let mut rig = Rig::new(&[(1, 5), (2, 5), (3, 5)]);
    let key = (1, 0x1000);
    // a free word: the compare-and-swap of 0 to the caller's id never succeeds
    let free = Churn::new(0);
    assert_eq!(rig.lock_wait(&free, key, 1), Err(PiError::Unsettled));
    assert_eq!(free.loads.get(), SETTLE_TRIES, "bounded looks");
    // a held word with no WAITERS bit: setting it never succeeds, so nothing is queued
    let held = Churn::new(2);
    assert_eq!(rig.lock_wait(&held, key, 1), Err(PiError::Unsettled));
    assert_eq!(held.word.get(), 2, "the word is as it was");
    assert!(!rig.still_waiting(1) && rig.is_empty(), "nothing queued");
    assert_eq!(donate::target(&rig.d, 1), None, "nothing donated");
    // the owner's unlock: the word never lets go
    let own = Churn::new(2);
    assert_eq!(rig.unlock(&own, key, 2), Err(PiError::Unsettled));
    assert!(rig.is_empty());
    assert_eq!(own.loads.get(), SETTLE_TRIES, "bounded looks");
    // and with a waiter queued: nothing is handed over, the queue and the graph are as they were
    let w = W(Cell::new(0));
    assert_eq!(rig.lock_wait(&w, key, 2), Ok(Lock::Acquired));
    assert!(matches!(rig.lock_wait(&w, key, 3), Ok(Lock::Blocked)));
    let held_by_2 = Churn::new(2 | WAITERS);
    assert_eq!(rig.unlock(&held_by_2, key, 2), Err(PiError::Unsettled));
    assert_eq!(held_by_2.loads.get(), SETTLE_TRIES, "bounded looks");
    assert!(rig.still_waiting(3), "the waiter is still queued");
    assert_eq!(
        donate::target(&rig.d, 3),
        Some(2),
        "and still lends to the owner"
    );
    rig.audit().unwrap();
    // poison returns after its bounded tries
    let p = Churn::new(2 | WAITERS);
    PiFutexes::poison(&p, 2);
    assert_eq!(p.loads.get(), SETTLE_TRIES);
}

/// T216 (1) on the refusal path: a lock that sets `WAITERS` and is then refused (it would close a cycle) leaves the bit clear when nobody is queued.
#[test]
fn a_refused_wait_leaves_no_waiters_bit() {
    let mut rig = Rig::new(&[(1, 5), (2, 6)]);
    let (wa, wb) = (W(Cell::new(0)), W(Cell::new(0)));
    let (ka, kb) = ((1, 0x1000), (1, 0x2000));
    rig.lock_wait(&wa, ka, 1).unwrap();
    rig.lock_wait(&wb, kb, 2).unwrap();
    assert!(matches!(rig.lock_wait(&wb, kb, 1), Ok(Lock::Blocked)));
    // thread 2 asking for 1's lock would close the cycle: refused, and thread 1's lock keeps the bit it had (nobody is queued on it)
    assert_eq!(rig.lock_wait(&wa, ka, 2), Err(PiError::BadState));
    assert_eq!(wa.0.get(), 1, "no waiter queued on it, no WAITERS bit");
    assert_eq!(
        wb.0.get(),
        2 | WAITERS,
        "the queued waiter's futex keeps it"
    );
}

/// The thread of a waiter that is handed the lock, in the order the owners hand it on: the order of the queue, read off by unlocking down it.
fn order_of_hand_overs(rig: &mut Rig, w: &W, key: (u64, u64), owner: u64) -> Vec<u64> {
    let mut order = Vec::new();
    let mut cur = owner;
    loop {
        match rig.unlock(w, key, cur) {
            Ok(Unlock::Handed { to }) => {
                assert_eq!(rig.take_outcome(to), Some(Outcome::Granted));
                order.push(to);
                cur = to;
            }
            Ok(Unlock::Free) => return order,
            other => panic!("{other:?}"),
        }
    }
}

/// NR10: the queue is in priority order and, among equals, in the order the waiters were filed: equal priorities stay first come first served, a higher
/// priority comes before the lower ones whenever it arrived, and the order is the same read off the hand-overs.
#[test]
fn equal_priorities_stay_in_arrival_order_and_a_higher_one_comes_first() {
    // the owner, then waiters 2..=9 of priorities 10 10 20 10 20 30 10 20, arriving in thread order
    let prios = [
        (1, 5),
        (2, 10),
        (3, 10),
        (4, 20),
        (5, 10),
        (6, 20),
        (7, 30),
        (8, 10),
        (9, 20),
    ];
    let mut rig = Rig::new(&prios);
    let w = W(Cell::new(0));
    let key = (1, 0x1000);
    assert_eq!(rig.lock_wait(&w, key, 1), Ok(Lock::Acquired));
    for t in 2..=9 {
        assert_eq!(rig.lock_wait(&w, key, t), Ok(Lock::Blocked));
        rig.audit().unwrap();
    }
    assert_eq!(
        order_of_hand_overs(&mut rig, &w, key, 1),
        [7, 4, 6, 9, 2, 3, 5, 8],
        "30, then the 20s in arrival order, then the 10s in arrival order"
    );
}

/// NR10: a waiter whose effective priority is raised while it is queued is marked (`mark_stale`) and files itself again: it moves to the end of its new level,
/// ahead of the lower ones; one that is raised to a level that does not exist yet starts it; one that is lowered goes behind the ones of its new level.
#[test]
fn a_waiter_raised_while_queued_is_filed_again_at_the_end_of_its_new_level() {
    let mut rig = Rig::new(&[(1, 5), (2, 10), (3, 10), (4, 10), (5, 20), (6, 20)]);
    let w = W(Cell::new(0));
    let key = (1, 0x1000);
    assert_eq!(rig.lock_wait(&w, key, 1), Ok(Lock::Acquired));
    for t in [2, 3, 4, 5, 6] {
        assert_eq!(rig.lock_wait(&w, key, t), Ok(Lock::Blocked));
    }
    // queue: 5 6 | 2 3 4. Raise 4 to 20: marked, and until it files again it is where it was
    rig.set_base(4, 20);
    assert!(rig.node(4).is_stale(), "the change marked its waiter");
    assert!(rig.marks >= 1);
    rig.audit().unwrap();
    rig.refile_marked();
    assert!(!rig.node(4).is_stale());
    assert_eq!(rig.node(4).filed_prio(), 20);
    rig.audit().unwrap();
    // raise 2 to 40: a level of its own, in front of the head, which takes the record's owner
    rig.set_base(2, 40);
    rig.refile_marked();
    rig.audit().unwrap();
    // lower 5 to 10: behind the 10s that were there
    rig.set_base(5, 10);
    rig.refile_marked();
    rig.audit().unwrap();
    assert_eq!(
        order_of_hand_overs(&mut rig, &w, key, 1),
        [2, 6, 4, 3, 5],
        "40; the 20s in the order they were filed (6, then 4 raised); the 10s (3, then 5 lowered)"
    );
}

/// NR10: a waiter that is raised and an unlock that comes before it has run: the unlock files the marked waiters again first, so the lock goes to the best
/// priority of now (PF2), and the one filed late is not skipped.
#[test]
fn an_unlock_picks_the_priority_of_now_not_the_one_a_waiter_was_filed_at() {
    let mut rig = Rig::new(&[(1, 5), (2, 10), (3, 10), (4, 10)]);
    let w = W(Cell::new(0));
    let key = (1, 0x1000);
    assert_eq!(rig.lock_wait(&w, key, 1), Ok(Lock::Acquired));
    for t in [2, 3, 4] {
        assert_eq!(rig.lock_wait(&w, key, t), Ok(Lock::Blocked));
    }
    rig.set_base(4, 30);
    assert_eq!(rig.unlock(&w, key, 1), Ok(Unlock::Handed { to: 4 }));
}

/// NR10: the head of a key leaves (a give-up) with others queued: the next waiter is the head, keeps the queue's order, and carries the record's owner, so
/// the owner's next unlock hands the lock to it (and the owner's death ends the queue), instead of finding a record that is not its own.
#[test]
fn the_head_leaving_hands_the_record_to_the_next_waiter() {
    for dies in [false, true] {
        let mut rig = Rig::new(&[(1, 5), (2, 30), (3, 20), (4, 20), (5, 10)]);
        let w = W(Cell::new(0));
        let key = (1, 0x1000);
        assert_eq!(rig.lock_wait(&w, key, 1), Ok(Lock::Acquired));
        for t in [5, 3, 2, 4] {
            assert_eq!(rig.lock_wait(&w, key, t), Ok(Lock::Blocked));
        }
        // queue: 2 | 3 4 | 5. The head (2) gives up, and then the new head (3)
        rig.cancel(2, Some(&w));
        rig.audit().unwrap();
        rig.cancel(3, Some(&w));
        rig.audit().unwrap();
        assert_eq!(rig.len(), 2);
        if dies {
            let (donor, dkey) = common::pi_donor(&rig.d, 1).expect("the waiters lend to the owner");
            assert!(
                rig.owner_died_one((1, donor), dkey, Some(w.0.get())),
                "the record is the owner's"
            );
            assert!(common::pi_donor(&rig.d, 1).is_none());
            let mut woken = rig.take_woken();
            woken.sort();
            assert_eq!(woken, [4, 5]);
            for t in [4, 5] {
                assert_eq!(rig.take_outcome(t), Some(Outcome::Died));
            }
        } else {
            assert_eq!(
                order_of_hand_overs(&mut rig, &w, key, 1),
                [4, 5],
                "the record kept its owner: the lock goes down the queue"
            );
        }
        assert!(rig.is_empty());
        rig.audit().unwrap();
    }
}

/// NR10: no operation of the PI futex allocates, and none can be refused for memory: lock, poll, a stale record's dissolution, the hand-over, a raised
/// waiter's filing again, a give-up and an owner's death run with every allocation counted, and none is made. (The rig's list of the woken is reserved before; the
/// nodes, the graph and the test's own lists are made before the flag is on.)
#[test]
fn no_pi_operation_allocates() {
    let mut rig = Rig::new(&[(1, 5), (2, 10), (3, 20), (4, 20), (5, 30), (6, 1), (7, 2)]);
    rig.woken.reserve(64);
    let words = [W(Cell::new(0)), W(Cell::new(0)), W(Cell::new(0))];
    let keys = [(1, 0x1000), (1, 0x1008), (1, 0x1010)];
    let mut outcomes = [None; 8];
    noalloc::forbid_allocation("the PI futex's operations", || {
        // futex 0: owner 1, waiters 2, 3, 4 (a level of two), 5; a poll that finds it held
        assert_eq!(rig.lock_wait(&words[0], keys[0], 1), Ok(Lock::Acquired));
        for t in [2, 3, 4, 5] {
            assert_eq!(rig.lock_wait(&words[0], keys[0], t), Ok(Lock::Blocked));
        }
        assert_eq!(
            rig.lock(&words[0], keys[0], 6, |_| true, false),
            Ok(Lock::WouldBlock)
        );
        // a raised waiter files itself again, the head gives up, the owner hands the lock on twice
        rig.set_base(2, 40);
        rig.refile_marked();
        rig.cancel(5, Some(&words[0]));
        for _ in 0..2 {
            let owner = words[0].0.get() & OWNER_MASK;
            if let Ok(Unlock::Handed { to }) = rig.unlock(&words[0], keys[0], owner) {
                outcomes[to as usize] = rig.take_outcome(to);
            }
        }
        // futex 1: owner 6 with waiters 7 and the previous owner; a stale record is dissolved by an unlock after a plain store of the word
        assert_eq!(rig.lock_wait(&words[1], keys[1], 6), Ok(Lock::Acquired));
        assert_eq!(rig.lock_wait(&words[1], keys[1], 7), Ok(Lock::Blocked));
        words[1].0.set(1 | WAITERS);
        assert_eq!(rig.unlock(&words[1], keys[1], 1), Ok(Unlock::Free));
        rig.take_outcome(7);
        // futex 2: the owner dies with two waiters: the record ends, the word is poisoned
        assert_eq!(rig.lock_wait(&words[2], keys[2], 6), Ok(Lock::Acquired));
        for t in [7, 5] {
            assert_eq!(rig.lock_wait(&words[2], keys[2], t), Ok(Lock::Blocked));
        }
        while let Some((donor, key)) = common::pi_donor(&rig.d, 6) {
            let word = Some(words[2].0.get());
            if rig.owner_died_one((6, donor), key, word) {
                PiFutexes::poison(&words[2], 6);
            }
        }
        rig.take_outcome(7);
        rig.take_outcome(5);
    });
    assert!(words[2].0.get() & OWNER_DIED != 0);
    rig.woken.clear();
    assert!(
        outcomes
            .iter()
            .filter(|o| **o == Some(Outcome::Granted))
            .count()
            >= 1
    );
    // (and the guard sees an allocation when there is one)
    let (_, n, _) = noalloc::count_allocations(|| std::hint::black_box(Box::new(7u64)));
    assert_eq!(n, 1);
}
