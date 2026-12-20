//! The futex table against an independent reference (a plain list of (key, waiter) in arrival
//! order), over random operation sequences.
//!
//! NR10: a sleeper is its thread's own `FutexNode`, linked into the table with no allocation. After every step the structure audits (`Futexes::audit`: every
//! ring whole in both directions, one head each, every node queued where it says it is), each sleeper's node reports the bucket its futex hashes to (a
//! requeue moves it), and a sleeper that leaves is found wherever a requeue put it.
mod common;
#[path = "common/noalloc.rs"]
mod noalloc;
use common::{Rng, SEEDS, STEPS};
use kcore::futex::{Arena, Futexes};
use std::collections::VecDeque;

#[global_allocator]
static ALLOC: noalloc::Guarded = noalloc::Guarded;

#[test]
fn random_waits_wakes_forgets_and_requeues_agree_with_the_list() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut arena = Arena::of(0..12);
        let mut f = Futexes::new();
        let mut model: Vec<((u64, u64), u64)> = vec![]; // arrival order
        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            let key = (rng.below(3), rng.below(3) * 4);
            match rng.below(5) {
                0 | 1 => {
                    let who = rng.below(12);
                    let existed = model.iter().any(|&(_, w)| w == who);
                    let node = arena.node_for(who);
                    if existed {
                        // (a thread sleeps on one word at a time: it leaves the first before it waits on the second)
                        assert!(f.leave_node(&arena, node), "{ctx}");
                    }
                    model.retain(|&(_, w)| w != who);
                    model.push((key, who));
                    f.enqueue(&arena, key.into(), kcore::futex::ALL_BITS, node);
                }
                2 => {
                    let n = rng.below(4);
                    let want: Vec<u64> = model
                        .iter()
                        .filter(|&&(k, _)| k == key)
                        .map(|&(_, w)| w)
                        .take(n as usize)
                        .collect();
                    model.retain(|&(_, w)| !want.contains(&w));
                    assert_eq!(f.wake(&arena, key.into(), n), want, "{ctx}");
                }
                3 => {
                    let who = rng.below(12);
                    let had = model.iter().any(|&(_, w)| w == who);
                    model.retain(|&(_, w)| w != who);
                    let node = arena.node_for(who);
                    assert_eq!(f.leave_node(&arena, node), had, "{ctx}");
                }
                _ => {
                    // a requeue within the bucket
                    let k2 = (rng.below(3), rng.below(3) * 4);
                    if k2 == key {
                        continue;
                    }
                    let (wake, rq) = (rng.below(3), rng.below(4));
                    let in_k1: Vec<u64> = model
                        .iter()
                        .filter(|&&(k, _)| k == key)
                        .map(|&(_, w)| w)
                        .collect();
                    let n_wake = (wake as usize).min(in_k1.len());
                    let n_move = (rq as usize).min(in_k1.len() - n_wake);
                    let mut got = vec![];
                    let r = Futexes::requeue(
                        &mut f,
                        None,
                        &arena,
                        (key.into(), k2.into()),
                        (wake, rq),
                        &mut |p| got.extend_from_slice(p),
                    );
                    assert_eq!(r, (n_wake, n_move), "{ctx}");
                    assert_eq!(got, in_k1[..n_wake], "{ctx}");
                    model.retain(|&(_, w)| !in_k1[..n_wake].contains(&w));
                    let moved: Vec<u64> = in_k1[n_wake..n_wake + n_move].to_vec();
                    model.retain(|&(_, w)| !moved.contains(&w));
                    model.extend(moved.into_iter().map(|w| (k2, w)));
                }
            }
            f.audit(&arena).unwrap_or_else(|e| panic!("{ctx}: {e}"));
            assert_eq!(f.len(&arena), model.len(), "{ctx}");
            for who in 0..12 {
                let asleep = model.iter().any(|&(_, w)| w == who);
                assert_eq!(
                    arena.get(who).unwrap().is_queued(),
                    asleep,
                    "{ctx}: sleeper {who}"
                );
            }
            for a in 0..3 {
                for b in 0..3 {
                    let k = (a, b * 4);
                    let want: Vec<u64> = model.iter().filter(|e| e.0 == k).map(|e| e.1).collect();
                    assert_eq!(
                        f.order_on(&arena, k.into()),
                        want,
                        "{ctx}: the queue of {k:?}"
                    );
                    assert_eq!(f.queued_on(&arena, k.into()), want.len(), "{ctx}");
                }
            }
        }
    }
}

// ---- NR10: the head of a key's queue ----

/// The oldest waiter of a key is its head; when it leaves, the next waiter takes its place and the queue keeps its order, whatever else leaves, joins or is
/// woken, against a `VecDeque` for each key. (The audit has the structure's side: one head for a key, in the bucket's list once.)
#[test]
fn the_head_leaving_hands_the_queue_to_the_next_waiter_in_order() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed ^ 0x4ead);
        let mut arena = Arena::of(0..24);
        let mut f = Futexes::new();
        let keys: Vec<kcore::futex::Key> = (0..3)
            .map(|i| kcore::futex::Key::private(1, 0x1000 + 4 * i))
            .collect();
        let mut model: Vec<VecDeque<u64>> = vec![VecDeque::new(); 3];
        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            let k = rng.below(3) as usize;
            match rng.below(6) {
                0 | 1 => {
                    // a thread that is not asleep waits
                    let free: Vec<u64> = (0..24)
                        .filter(|w| !model.iter().any(|q| q.contains(w)))
                        .collect();
                    if free.is_empty() {
                        continue;
                    }
                    let who = free[rng.below(free.len() as u64) as usize];
                    let node = arena.node_for(who);
                    f.enqueue(&arena, keys[k], kcore::futex::ALL_BITS, node);
                    model[k].push_back(who);
                }
                2 | 3 => {
                    // the oldest waiter of the key leaves (a timeout or a kill)
                    let Some(&head) = model[k].front() else {
                        continue;
                    };
                    let node = arena.node_for(head);
                    assert!(f.leave_node(&arena, node), "{ctx}");
                    model[k].pop_front();
                }
                4 => {
                    // one from the middle or the end leaves
                    if model[k].is_empty() {
                        continue;
                    }
                    let i = rng.below(model[k].len() as u64) as usize;
                    let who = model[k].remove(i).unwrap();
                    let node = arena.node_for(who);
                    assert!(f.leave_node(&arena, node), "{ctx}");
                }
                _ => {
                    let n = 1 + rng.below(2);
                    let want: Vec<u64> = (0..(n as usize).min(model[k].len()))
                        .map(|_| model[k].pop_front().unwrap())
                        .collect();
                    assert_eq!(f.wake(&arena, keys[k], n), want, "{ctx}");
                }
            }
            f.audit(&arena).unwrap_or_else(|e| panic!("{ctx}: {e}"));
            for (i, q) in model.iter().enumerate() {
                assert_eq!(
                    f.order_on(&arena, keys[i]),
                    q.iter().copied().collect::<Vec<_>>(),
                    "{ctx}: key {i}"
                );
            }
        }
    }
}

// ---- OF4: shared keys, bitsets and requeue, against the same kind of reference ----

use kcore::futex::{key_of, FutexNode, FutexTable, Key, Left, LocalBuckets, Mapped, ALL_BITS};

/// One sleeper of the reference: arrival order is the order in the list, and a queue is the sleepers of one key in that order.
#[derive(Clone, Copy)]
struct Ref {
    key: Key,
    mask: u32,
    who: u64,
}

fn random_key(rng: &mut Rng) -> Key {
    if rng.chance(50) {
        Key::private(1 + rng.below(3), rng.below(4) * 4)
    } else {
        // (the numbers are those of the private keys: a private and a shared key must never meet)
        {
            let n = 1 + rng.below(3);
            Key::shared(kcore::aspace::VmoRef { id: n, uid: n }, rng.below(4) * 4)
        }
    }
}

fn all_keys() -> Vec<Key> {
    let mut v = vec![];
    for n in 1..=3u64 {
        for a in 0..4u64 {
            v.push(Key::private(n, a * 4));
            v.push(Key::shared(kcore::aspace::VmoRef { id: n, uid: n }, a * 4));
        }
    }
    v
}

/// KSC3: the table's size is the hart count's (`buckets_for`), and nothing in it caps at 64: the same walk at 64, 256 and 4096 buckets.
#[test]
fn shared_keys_bitsets_and_requeue_agree_with_the_reference_at_64_buckets() {
    shared_keys_walk(64, SEEDS);
}

#[test]
fn shared_keys_bitsets_and_requeue_agree_with_the_reference_at_256_buckets() {
    shared_keys_walk(256, SEEDS / 3);
}

#[test]
fn shared_keys_bitsets_and_requeue_agree_with_the_reference_at_4096_buckets() {
    shared_keys_walk(4096, SEEDS / 15);
}

fn shared_keys_walk(buckets: usize, seeds: u64) {
    let keys = all_keys();
    for seed in 0..seeds {
        let mut rng = Rng::new(seed ^ 0x0f4);
        let t = FutexTable::new(LocalBuckets::with_buckets(buckets));
        let node = |who: u64| -> &'static FutexNode { t.buckets_ref().node_of(who) };
        let mut model: Vec<Ref> = vec![];
        // the key a sleeper queued on: what its thread remembers when it gives up (a requeue moves it without telling it)
        let mut held: Vec<Option<Key>> = vec![None; 12];
        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            match rng.below(8) {
                0 | 1 => {
                    let who = rng.below(12);
                    if model.iter().any(|e| e.who == who) {
                        continue; // (a thread sleeps on one word at a time)
                    }
                    let key = random_key(&mut rng);
                    let mask = [1, 2, 3, 4, ALL_BITS][rng.below(5) as usize];
                    if rng.below(8) == 0 {
                        // (the word differs: the check says no and nothing is queued)
                        assert!(!t.enqueue_if(key, mask, node(who), || false), "{ctx}");
                        continue;
                    }
                    assert!(t.enqueue_if(key, mask, node(who), || true), "{ctx}");
                    held[who as usize] = Some(key);
                    model.push(Ref { key, mask, who });
                }
                2 => {
                    let key = random_key(&mut rng);
                    let n = rng.below(4);
                    let bits = [1, 2, 4, 6, ALL_BITS][rng.below(5) as usize];
                    let want: Vec<u64> = model
                        .iter()
                        .filter(|e| e.key == key && e.mask & bits != 0)
                        .map(|e| e.who)
                        .take(n as usize)
                        .collect();
                    model.retain(|e| !want.contains(&e.who));
                    let mut got = vec![];
                    let k = t.wake_with(key, n, bits, |part| got.extend_from_slice(part));
                    assert_eq!((got.clone(), k), (want.clone(), want.len()), "{ctx}");
                }
                3 | 5 => {
                    // a requeue, through both buckets of the pair (or the one they share): the check is the word's, sometimes false
                    let (k1, k2) = (random_key(&mut rng), random_key(&mut rng));
                    if k1 == k2 {
                        continue; // (the call refuses it before the table)
                    }
                    let (wake, rq) = (rng.below(4), rng.below(5));
                    let yes = rng.below(5) != 0;
                    let in_k1: Vec<u64> = model
                        .iter()
                        .filter(|e| e.key == k1)
                        .map(|e| e.who)
                        .collect();
                    let n_wake = (wake as usize).min(in_k1.len());
                    let n_move = (rq as usize).min(in_k1.len() - n_wake);
                    let mut got = vec![];
                    let r = t.requeue(
                        (k1, k2),
                        (wake, rq),
                        || yes,
                        |part| got.extend_from_slice(part),
                    );
                    if !yes {
                        assert_eq!(r, None, "{ctx}: a refused check does nothing");
                        continue;
                    }
                    assert_eq!(
                        r,
                        Some((n_wake, n_move)),
                        "{ctx}: nothing is refused for memory, every sleeper asked for moves"
                    );
                    assert_eq!(got, in_k1[..n_wake], "{ctx}: the woken, oldest first");
                    model.retain(|e| !in_k1[..n_wake].contains(&e.who));
                    // the moved ones go to the end of the destination's queue, in order, keeping their bits
                    let moved: Vec<Ref> = in_k1[n_wake..n_wake + n_move]
                        .iter()
                        .map(|w| *model.iter().find(|e| e.who == *w).unwrap())
                        .collect();
                    model.retain(|e| !moved.iter().any(|m| m.who == e.who));
                    model.extend(moved.into_iter().map(|e| Ref { key: k2, ..e }));
                }
                4 => {
                    // a sleeper gives up (a timeout, a kill, an interrupt) with the key it queued on, however stale: it is found wherever a requeue put it
                    let who = rng.below(12);
                    let Some(h) = held[who as usize] else {
                        continue;
                    };
                    let at = model.iter().find(|e| e.who == who).map(|e| e.key);
                    let want = match at {
                        None => Left::Gone,
                        Some(k) if k == h => Left::Home,
                        Some(_) => Left::Moved,
                    };
                    if rng.chance(50) {
                        assert_eq!(t.leave_at(h, node(who)), want, "{ctx}");
                    } else {
                        assert_eq!(t.leave(h, node(who)), want != Left::Gone, "{ctx}");
                    }
                    model.retain(|e| e.who != who);
                }
                _ => {
                    // the plain wake of the old tests: every bit
                    let key = random_key(&mut rng);
                    let want: Vec<u64> = model
                        .iter()
                        .filter(|e| e.key == key)
                        .map(|e| e.who)
                        .take(2)
                        .collect();
                    model.retain(|e| !want.contains(&e.who));
                    assert_eq!(t.wake(key, 2), want, "{ctx}");
                }
            }
            assert_eq!(t.len(), model.len(), "{ctx}: no sleeper lost or made up");
            for who in 0..12u64 {
                let Some(h) = held[who as usize] else {
                    continue;
                };
                let at = model.iter().find(|e| e.who == who).map(|e| e.key);
                assert_eq!(
                    t.still_queued(node(who)),
                    at.is_some(),
                    "{ctx}: sleeper {who}"
                );
                if let Some(k) = at {
                    // the node says the futex it sleeps on and the bucket that futex hashes to (a requeue wrote both under its locks)
                    assert_eq!(
                        node(who).key(),
                        k,
                        "{ctx}: sleeper {who}'s futex (it queued on {h:?})"
                    );
                    assert_eq!(
                        node(who).bucket(),
                        t.bucket_of(k),
                        "{ctx}: sleeper {who}'s bucket"
                    );
                }
            }
            // the buckets audit (the whole table at 64 buckets every step, every 16th at more) and every queue is the model's, in order
            if buckets <= 64 || step % 16 == 0 {
                t.for_each_bucket(|f, n| f.audit(n).unwrap_or_else(|e| panic!("{ctx}: {e}")));
                for &k in &keys {
                    let want: Vec<u64> =
                        model.iter().filter(|e| e.key == k).map(|e| e.who).collect();
                    assert_eq!(
                        t.with_key(k, |f, n| f.order_on(n, k)),
                        want,
                        "{ctx}: the queue of {k:?}"
                    );
                }
            }
        }
    }
}

/// A shared key is the VMO and the offset in it, whatever address and whatever process: two spaces that map one VMO at different addresses, with
/// different first pages, name one futex; a private key is the process and the address, and never meets a shared one.
#[test]
fn a_shared_key_is_the_vmo_and_the_offset_and_nothing_else() {
    // process 3 maps pages 2.. of VMO 9 at 0x4000_0000; process 5 maps pages 0.. of it at 0x7000_0000: the word at byte 0x2040 of the VMO
    let a = Mapped {
        vmo: kcore::aspace::VmoRef { id: 9, uid: 9 },
        vmo_page: 2,
        start: 0x4000_0000,
    };
    let b = Mapped {
        vmo: kcore::aspace::VmoRef { id: 9, uid: 9 },
        vmo_page: 0,
        start: 0x7000_0000,
    };
    let ka = key_of(true, 3, 0x4000_0040, &a);
    let kb = key_of(true, 5, 0x7000_2040, &b);
    assert_eq!(
        ka,
        Key::shared(kcore::aspace::VmoRef { id: 9, uid: 9 }, 0x2040)
    );
    assert_eq!(ka, kb, "the same word through two mappings");
    // a private futex is its process's: the same words are two futexes, and neither is the shared one
    let pa = key_of(false, 3, 0x4000_0040, &a);
    let pb = key_of(false, 5, 0x7000_2040, &b);
    assert!(pa != pb && pa != ka && pb != kb);
    // numbers that coincide with a private key's do not make a shared key meet it
    assert!(
        Key::private(9, 0x2040) != Key::shared(kcore::aspace::VmoRef { id: 9, uid: 9 }, 0x2040)
    );
    // and a wake through the other mapping finds the sleeper
    let t = FutexTable::new(LocalBuckets::new());
    assert!(t.enqueue_if(ka, ALL_BITS, t.buckets_ref().node_of(1), || true));
    t.wait(pb, 2);
    assert_eq!(t.wake(kb, 5), [1]);
    assert_eq!(t.wake(pa, 5), Vec::<u64>::new());
}

/// VID1 (OD415 (2), CNT1): the VMO of a shared key is its **uid**. Two keys of one id and one offset whose VMOs have different uids are two futexes (the id's
/// place was another VMO's when the sleeper slept: the new VMO's wake must not wake it), and two keys of one uid and one offset meet whatever their ids (the
/// id is only where the store keeps the VMO). Equality, order and the bucket all follow the uid: the table is checked through its waits and wakes.
#[test]
fn a_shared_key_is_told_apart_by_the_uid_and_not_by_the_id() {
    use kcore::aspace::VmoRef;
    let (old, new) = (VmoRef { id: 5, uid: 100 }, VmoRef { id: 5, uid: 101 });
    let other_id = VmoRef { id: 6, uid: 100 };
    let (ko, kn, kx) = (
        Key::shared(old, 0x40),
        Key::shared(new, 0x40),
        Key::shared(other_id, 0x40),
    );
    assert!(ko != kn, "one id and one offset, two uids: two futexes");
    assert!(ko == kx, "one uid and one offset, two ids: one futex");
    assert_eq!(ko.cmp(&kx), core::cmp::Ordering::Equal);
    assert_ne!(ko.cmp(&kn), core::cmp::Ordering::Equal);
    for buckets in [64usize, 256, 4096] {
        assert_eq!(
            kcore::futex::bucket_of(ko, buckets),
            kcore::futex::bucket_of(kx, buckets),
            "the bucket follows the uid"
        );
    }
    let t = FutexTable::new(LocalBuckets::new());
    t.wait(ko, 1);
    t.wait(kn, 2);
    // a wake of the new VMO's word wakes its own sleeper and never the old one's
    assert_eq!(t.wake(kn, 5), [2]);
    // the other id of the old uid finds the old sleeper
    assert_eq!(t.wake(kx, 5), [1]);
}

/// A bitset wake leaves the sleepers it does not name asleep and in their order; the plain wake is every bit.
#[test]
fn a_bitset_wake_names_its_sleepers() {
    let t = FutexTable::new(LocalBuckets::new());
    let k = Key::shared(kcore::aspace::VmoRef { id: 4, uid: 4 }, 0x10);
    for (who, mask) in [(1, 0b01), (2, 0b10), (3, 0b11), (4, 0b10), (5, 0b01)] {
        t.wait_masked(k, mask, who);
    }
    let mut got = vec![];
    assert_eq!(t.wake_with(k, 2, 0b10, |p| got.extend_from_slice(p)), 2);
    assert_eq!(got, [2, 3], "the oldest two that wait for bit 1");
    got.clear();
    assert_eq!(t.wake_with(k, 9, 0b10, |p| got.extend_from_slice(p)), 1);
    assert_eq!(got, [4]);
    assert_eq!(t.wake(k, 9), [1, 5], "the rest, in order");
}

/// Buckets that count how many times a bucket's lock is taken, and the longest walk of a bucket's key heads that was reported.
struct Counting {
    inner: LocalBuckets,
    takes: std::cell::Cell<usize>,
    walked: std::cell::Cell<u32>,
}

impl Counting {
    fn new(n: usize) -> Counting {
        Counting {
            inner: LocalBuckets::with_buckets(n),
            takes: std::cell::Cell::new(0),
            walked: std::cell::Cell::new(0),
        }
    }
}

impl kcore::futex::Buckets for Counting {
    type N = LocalBuckets;
    fn nodes(&self) -> &LocalBuckets {
        &self.inner
    }
    fn count(&self) -> usize {
        self.inner.count()
    }
    fn with<R>(&self, b: usize, f: impl FnOnce(&mut kcore::futex::Futexes) -> R) -> R {
        self.takes.set(self.takes.get() + 1);
        self.inner.with(b, f)
    }
    fn walked(&self, steps: u32) {
        self.walked.set(self.walked.get().max(steps));
    }
}

/// NR10: a sleeper that leaves (a timeout, a kill, an interrupt) takes one bucket lock, the one its node names, and walks nothing, whatever the other
/// sleepers are: the same one take with 16 and with 1500 sleepers of other processes spread over the table, and with a thousand more on its own futex (the
/// old end of a process took every bucket it had a sleeper in, and a leave searched the queue).
#[test]
fn a_sleeper_that_leaves_takes_one_bucket_lock_whatever_the_others_are() {
    for others in [16u64, 1500] {
        let t = FutexTable::new(Counting::new(1024));
        let node = |who: u64| -> &'static FutexNode { t.buckets_ref().inner.node_of(who) };
        let enqueue = |k: Key, who: u64| assert!(t.enqueue_if(k, ALL_BITS, node(who), || true));
        // process 1: five sleepers on one futex, one on each of two others (private), and one on a shared futex
        let mine = [
            Key::private(1, 0x1000),
            Key::private(1, 0x1000),
            Key::private(1, 0x1000),
            Key::private(1, 0x1000),
            Key::private(1, 0x1000),
            Key::private(1, 0x2000),
            Key::private(1, 0x3040),
            Key::shared(kcore::aspace::VmoRef { id: 7, uid: 7 }, 0x80),
        ];
        let mut who = 0;
        for k in mine {
            who += 1;
            enqueue(k, who);
        }
        for i in 0..others {
            who += 1;
            enqueue(Key::private(2 + i % 50, 0x1000 + 4 * i), who);
        }
        // (and a crowd on one futex: the sleeper that leaves is in the middle of it)
        let crowd = Key::private(9, 0x9000);
        let first_crowd = who + 1;
        for _ in 0..1000 {
            who += 1;
            enqueue(crowd, who);
        }
        let before = t.len();
        t.buckets_ref().walked.set(0);
        let mut leavers: Vec<(u64, Key)> = mine
            .iter()
            .enumerate()
            .map(|(i, &k)| (i as u64 + 1, k))
            .collect();
        leavers.push((first_crowd + 500, crowd));
        leavers.push((first_crowd, crowd)); // the head of the crowd
        let n = leavers.len();
        for (who, k) in leavers {
            let takes0 = t.buckets_ref().takes.get();
            assert_eq!(t.leave_at(k, node(who)), Left::Home);
            assert_eq!(
                t.buckets_ref().takes.get() - takes0,
                1,
                "{others} others: sleeper {who} took one bucket lock (a sweep of the table is 1024)"
            );
        }
        assert_eq!(t.len(), before - n, "exactly the leavers left");
        assert_eq!(t.buckets_ref().walked.get(), 0, "a leave walks no heads");
        t.for_each_bucket(|f, nodes| f.audit(nodes).unwrap());
        // one that already left: found gone in one take as well
        let takes0 = t.buckets_ref().takes.get();
        assert_eq!(t.leave_at(crowd, node(first_crowd)), Left::Gone);
        assert_eq!(t.buckets_ref().takes.get() - takes0, 1);
    }
}

/// A sleeper requeued through more buckets than a mask of 64 bits could name leaves from the last one, in one lock take, and is told it was moved: its node
/// names the bucket it is in (a requeue writes it under both locks), so no search follows the sleeper from the bucket it started in.
#[test]
fn a_sleeper_requeued_through_many_buckets_leaves_from_its_last_one() {
    let n = 4096;
    let t = FutexTable::new(Counting::new(n));
    let node = t.buckets_ref().inner.node_of(1);
    let first = Key::private(1, 0x1000);
    assert!(t.enqueue_if(first, ALL_BITS, node, || true));
    // requeues from the key a sleeper is on to a key in a new bucket, so that the bucket numbers a mask of 64 bits cannot hold are used
    let mut at = first;
    let mut seen = std::collections::BTreeSet::new();
    seen.insert(t.bucket_of(at));
    let mut i = 1u64;
    while seen.len() < 90 {
        let next = Key::private(1, 0x1000 + 64 * i);
        i += 1;
        if seen.contains(&t.bucket_of(next)) {
            continue;
        }
        seen.insert(t.bucket_of(next));
        let r = t.requeue((at, next), (0, 1), || true, |_| {});
        assert_eq!(r, Some((0, 1)));
        assert_eq!(
            node.bucket(),
            t.bucket_of(next),
            "the node names its new bucket"
        );
        assert_eq!(node.key(), next);
        at = next;
    }
    assert!(seen.len() > 64);
    assert!(t.still_queued(node), "found, ninety buckets on");
    let takes0 = t.buckets_ref().takes.get();
    assert_eq!(t.leave_at(first, node), Left::Moved);
    assert_eq!(
        t.buckets_ref().takes.get() - takes0,
        1,
        "one take, however far it was moved"
    );
    assert!(!t.still_queued(node));
    assert_eq!(t.leave_at(first, node), Left::Gone);
    assert_eq!(t.len(), 0);
    t.for_each_bucket(|f, nodes| f.audit(nodes).unwrap());
}

/// NR10: no operation of the futex table allocates, and none can be refused for memory: 200 threads wait on 200 futexes, thirty more crowd one, requeues move them
/// (some are woken on the way), bitset wakes, wakes and give-ups end the waits, and the allocator that counts every allocation of this thread sees none. The nodes,
/// the table and the test's own arrays are made before the count begins.
#[test]
fn no_futex_operation_allocates() {
    let t = FutexTable::new(LocalBuckets::with_buckets(256));
    let nodes: Vec<&'static FutexNode> = (0..230).map(|w| t.buckets_ref().node_of(w)).collect();
    let keys: Vec<Key> = (0..200u64)
        .map(|i| Key::private(1 + i % 5, 0x1000 + 4 * i))
        .collect();
    let crowd = (Key::private(1, 0x8000), Key::private(1, 0x8004));
    let mut woken = [0u64; 512];
    let mut n = 0usize;
    noalloc::forbid_allocation("the futex table's operations", || {
        let mut note = |p: &[u64]| {
            for &w in p {
                woken[n] = w;
                n += 1;
            }
        };
        for i in 0..200 {
            assert!(t.enqueue_if(
                keys[i],
                if i % 3 == 0 { 0b01 } else { ALL_BITS },
                nodes[i],
                || true
            ));
        }
        for node in &nodes[200..230] {
            assert!(t.enqueue_if(crowd.0, ALL_BITS, node, || true));
        }
        // a refused check queues nothing, and costs nothing
        assert!(!t.enqueue_if(crowd.0, ALL_BITS, nodes[0], || false));
        // requeues: the crowd's oldest are woken and the rest moved (more than a wake's batch of sixteen), and one sleeper at a time to a futex of another bucket
        assert_eq!(t.requeue(crowd, (3, 20), || true, &mut note), Some((3, 20)));
        assert_eq!(t.requeue(crowd, (0, 5), || true, &mut note), Some((0, 5)));
        for i in 0..50 {
            let to = keys[199 - i];
            assert_eq!(
                t.requeue((keys[i], to), (0, 1), || true, &mut note),
                Some((0, 1))
            );
        }
        // a bitset wake that skips the sleepers it does not name, and plain wakes
        assert_eq!(t.wake_with(keys[60], 5, 0b10, &mut note), 0);
        assert_eq!(t.wake_with(keys[63], 5, 0b01, &mut note), 1);
        assert_eq!(t.wake_with(crowd.1, 100, ALL_BITS, &mut note), 25);
        assert_eq!(t.wake_with(crowd.0, 100, ALL_BITS, &mut note), 2);
        // give-ups: from where the sleeper queued (a requeue moved it: `Moved`), and from a futex it was never moved from
        assert_eq!(t.leave_at(keys[0], nodes[0]), Left::Moved);
        assert_eq!(t.leave_at(keys[100], nodes[100]), Left::Home);
        assert!(t.leave(keys[101], nodes[101]));
        assert!(!t.leave(keys[101], nodes[101]));
        for key in &keys {
            t.wake_with(*key, 5, ALL_BITS, &mut note);
        }
        assert_eq!(t.len(), 0);
    });
    assert!(t.is_empty());
    assert!(n > 100, "{n} were woken");
    t.for_each_bucket(|f, nodes| f.audit(nodes).unwrap());
    // (and the guard sees an allocation when there is one)
    let (_, count, _) = noalloc::count_allocations(|| std::hint::black_box(vec![1u8]));
    assert_eq!(count, 1);
}
