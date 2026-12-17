//! The futex table against an independent reference (a plain list of (key, waiter) in arrival
//! order), over random operation sequences.
mod common;
use common::{Rng, SEEDS, STEPS};
use kcore::futex::Futexes;

#[test]
fn random_waits_wakes_and_forgets_agree_with_the_list() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut f = Futexes::new();
        let mut model: Vec<((u64, u64), u64)> = vec![]; // arrival order
        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            let key = (rng.below(3), rng.below(3) * 4);
            match rng.below(5) {
                0 | 1 => {
                    let who = rng.below(12);
                    let existed = model.iter().any(|&(_, w)| w == who);
                    model.retain(|&(_, w)| w != who);
                    model.push((key, who));
                    assert_eq!(f.wait(key, who).unwrap(), !existed, "{ctx}");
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
                    assert_eq!(f.wake(key, n).unwrap(), want, "{ctx}");
                }
                3 => {
                    let who = rng.below(12);
                    let had = model.iter().any(|&(_, w)| w == who);
                    model.retain(|&(_, w)| w != who);
                    assert_eq!(f.forget(who), had, "{ctx}");
                }
                _ => {
                    let pid = rng.below(3);
                    let mut want: Vec<u64> = model
                        .iter()
                        .filter(|&&((p, _), _)| p == pid)
                        .map(|&(_, w)| w)
                        .collect();
                    model.retain(|&((p, _), _)| p != pid);
                    if rng.below(2) == 0 {
                        let mut got = f.forget_process(pid);
                        want.sort();
                        got.sort();
                        assert_eq!(got, want, "{ctx}");
                    } else {
                        // (the form that allocates nothing: the same state afterwards, which the checks below compare with the model)
                        f.forget_process_quiet(pid);
                    }
                }
            }
            assert_eq!(f.len(), model.len(), "{ctx}");
            for &(_, w) in &model {
                assert!(f.contains(w), "{ctx}");
            }
        }
    }
}

// ---- OF4: shared keys, bitsets and requeue, against the same kind of reference ----

use kcore::futex::{key_of, FutexTable, Key, LocalBuckets, Mapped, ProcIndex, ALL_BITS};
use std::sync::Arc;

/// One sleeper of the reference: arrival order is the order in the list, and a queue is the sleepers of one key in that order.
#[derive(Clone, Copy)]
struct Ref {
    key: Key,
    pid: u64,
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

/// What a sleeper of the harness remembers about its wait: the key it queued on and the mark `enqueue_if` gave it. A requeue moves it without telling it, so
/// the key it holds goes stale, which is the case `still_queued` and `leave` are for.
#[derive(Clone, Copy)]
struct Held {
    key: Key,
    mark: u64,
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
    for seed in 0..seeds {
        let mut rng = Rng::new(seed ^ 0x0f4);
        let t = FutexTable::new(LocalBuckets::with_buckets(buckets));
        let index: Vec<Arc<ProcIndex>> = (0..3).map(|_| ProcIndex::new(buckets).unwrap()).collect();
        let mut model: Vec<Ref> = vec![];
        let mut held: Vec<Option<Held>> = vec![None; 12];
        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            match rng.below(7) {
                0 | 1 => {
                    let who = rng.below(12);
                    if model.iter().any(|e| e.who == who) {
                        continue; // (a thread sleeps on one word at a time)
                    }
                    let key = random_key(&mut rng);
                    // (a private futex's sleeper is a thread of the key's process)
                    let pid = key.pid().unwrap_or(1 + rng.below(3));
                    let mask = [1, 2, 3, 4, ALL_BITS][rng.below(5) as usize];
                    let mark = t
                        .enqueue_indexed(
                            key,
                            (pid, mask),
                            who,
                            Some(&index[pid as usize - 1]),
                            || true,
                        )
                        .unwrap()
                        .expect("the check said yes");
                    held[who as usize] = Some(Held { key, mark });
                    model.push(Ref {
                        key,
                        pid,
                        mask,
                        who,
                    });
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
                3 => {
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
                    let r = t
                        .requeue(
                            (k1, k2),
                            (wake, rq),
                            || yes,
                            |part| got.extend_from_slice(part),
                        )
                        .unwrap();
                    if !yes {
                        assert_eq!(r, None, "{ctx}: a refused check does nothing");
                        continue;
                    }
                    assert_eq!(r, Some((n_wake, n_move)), "{ctx}");
                    assert_eq!(got, in_k1[..n_wake], "{ctx}: the woken, oldest first");
                    model.retain(|e| !in_k1[..n_wake].contains(&e.who));
                    // the moved ones go to the end of the destination's queue, in order, keeping their bits and their process
                    let moved: Vec<Ref> = in_k1[n_wake..n_wake + n_move]
                        .iter()
                        .map(|w| *model.iter().find(|e| e.who == *w).unwrap())
                        .collect();
                    model.retain(|e| !moved.iter().any(|m| m.who == e.who));
                    model.extend(moved.into_iter().map(|e| Ref { key: k2, ..e }));
                }
                4 => {
                    // a sleeper gives up (a timeout, a kill, an interrupt) with the key and the mark it queued with, however stale
                    let who = rng.below(12);
                    let had = model.iter().any(|e| e.who == who);
                    let Some(h) = held[who as usize] else {
                        continue;
                    };
                    assert_eq!(t.leave(h.key, h.mark, who), had, "{ctx}");
                    model.retain(|e| e.who != who);
                }
                5 => {
                    let pid = 1 + rng.below(3);
                    let mut want: Vec<u64> = model
                        .iter()
                        .filter(|e| e.pid == pid)
                        .map(|e| e.who)
                        .collect();
                    model.retain(|e| !want.contains(&e.who));
                    if rng.below(2) == 0 {
                        let mut got = t.forget_process(pid);
                        want.sort();
                        got.sort();
                        assert_eq!(got, want, "{ctx}");
                    } else {
                        // (by the process's index: the buckets it names are the only ones visited)
                        t.forget_process_quiet(pid, &index[pid as usize - 1]);
                    }
                    assert!(
                        index[pid as usize - 1].is_empty(),
                        "{ctx}: the index of process {pid} is empty once its sleepers are gone"
                    );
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
                    assert_eq!(t.wake(key, 2).unwrap().to_vec(), want, "{ctx}");
                }
            }
            assert_eq!(t.len(), model.len(), "{ctx}: no sleeper lost or made up");
            for who in 0..12u64 {
                let Some(h) = held[who as usize] else {
                    continue;
                };
                let asleep = model.iter().any(|e| e.who == who);
                assert_eq!(
                    t.still_queued(h.key, h.mark, who),
                    asleep,
                    "{ctx}: sleeper {who}"
                );
            }
            // the by-process set of each bucket has exactly the model's sleepers of the process, summed over the buckets, and the process's index names
            // exactly the buckets that hold one of them (the whole table is looked at every step at 64 buckets, every 16th at more)
            if buckets <= 64 || step % 16 == 0 {
                for pid in 1..=3u64 {
                    let mut indexed = 0;
                    t.for_each_bucket(|f| indexed += f.indexed(pid));
                    let want = model.iter().filter(|e| e.pid == pid).count();
                    assert_eq!(indexed, want, "{ctx}: the sleepers of process {pid}");
                    let mut named = std::collections::BTreeSet::new();
                    let mut at = 0;
                    while let Some(b) = index[pid as usize - 1].next_bucket(at) {
                        named.insert(b);
                        at = b + 1;
                    }
                    let held: std::collections::BTreeSet<usize> = model
                        .iter()
                        .filter(|e| e.pid == pid)
                        .map(|e| t.bucket_of(e.key))
                        .collect();
                    assert_eq!(
                        named, held,
                        "{ctx}: the buckets process {pid} has sleepers in"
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
    assert!(t
        .enqueue_if(ka, (3, ALL_BITS), 1, || true)
        .unwrap()
        .is_some());
    assert!(t.wait(pb, 2).unwrap());
    assert_eq!(t.wake(kb, 5).unwrap().to_vec(), [1]);
    assert_eq!(t.wake(pa, 5).unwrap().to_vec(), Vec::<u64>::new());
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
    assert!(t
        .enqueue_if(ko, (3, ALL_BITS), 1, || true)
        .unwrap()
        .is_some());
    assert!(t
        .enqueue_if(kn, (4, ALL_BITS), 2, || true)
        .unwrap()
        .is_some());
    // a wake of the new VMO's word wakes its own sleeper and never the old one's
    assert_eq!(t.wake(kn, 5).unwrap().to_vec(), [2]);
    // the other id of the old uid finds the old sleeper
    assert_eq!(t.wake(kx, 5).unwrap().to_vec(), [1]);
}

/// A bitset wake leaves the sleepers it does not name asleep and in their order; the plain wake is every bit.
#[test]
fn a_bitset_wake_names_its_sleepers() {
    let t = FutexTable::new(LocalBuckets::new());
    let k = Key::shared(kcore::aspace::VmoRef { id: 4, uid: 4 }, 0x10);
    for (who, mask) in [(1, 0b01), (2, 0b10), (3, 0b11), (4, 0b10), (5, 0b01)] {
        assert!(t.enqueue_if(k, (7, mask), who, || true).unwrap().is_some());
    }
    let mut got = vec![];
    assert_eq!(t.wake_with(k, 2, 0b10, |p| got.extend_from_slice(p)), 2);
    assert_eq!(got, [2, 3], "the oldest two that wait for bit 1");
    got.clear();
    assert_eq!(t.wake_with(k, 9, 0b10, |p| got.extend_from_slice(p)), 1);
    assert_eq!(got, [4]);
    assert_eq!(t.wake(k, 9).unwrap().to_vec(), [1, 5], "the rest, in order");
}

/// Buckets that count how many times a bucket's lock is taken.
struct Counting {
    inner: LocalBuckets,
    takes: std::cell::Cell<usize>,
}

impl kcore::futex::Buckets for Counting {
    fn count(&self) -> usize {
        self.inner.count()
    }
    fn with<R>(&self, b: usize, f: impl FnOnce(&mut kcore::futex::Futexes) -> R) -> R {
        self.takes.set(self.takes.get() + 1);
        self.inner.with(b, f)
    }
    fn requeue_epoch(&self) -> &std::sync::atomic::AtomicU64 {
        self.inner.requeue_epoch()
    }
}

/// KSC3: the end of a process visits the buckets it has sleepers in and no others, whatever the other processes hold: the same visits with 16 and with
/// 1500 sleepers of other processes spread over the table (the old sweep took every bucket, and in each searched every sleeper for the process's).
#[test]
fn the_end_of_a_process_visits_only_its_own_buckets() {
    for others in [16u64, 1500] {
        let n = 1024;
        let t = FutexTable::new(Counting {
            inner: LocalBuckets::with_buckets(n),
            takes: std::cell::Cell::new(0),
        });
        let mine = ProcIndex::new(n).unwrap();
        let theirs = ProcIndex::new(n).unwrap();
        // process 1: five sleepers on one futex, one on each of two others (private), and one on a shared futex
        let keys = [
            Key::private(1, 0x1000),
            Key::private(1, 0x2000),
            Key::private(1, 0x3040),
            Key::shared(kcore::aspace::VmoRef { id: 7, uid: 7 }, 0x80),
        ];
        let mut who = 0;
        for (i, k) in keys.iter().enumerate() {
            for _ in 0..(if i == 0 { 5 } else { 1 }) {
                who += 1;
                t.enqueue_indexed(*k, (1, ALL_BITS), who, Some(&mine), || true)
                    .unwrap()
                    .unwrap();
            }
        }
        for i in 0..others {
            who += 1;
            let k = Key::private(2 + i % 50, 0x1000 + 4 * i);
            t.enqueue_indexed(k, (k.pid().unwrap(), ALL_BITS), who, Some(&theirs), || true)
                .unwrap()
                .unwrap();
        }
        let its_buckets = mine.count();
        assert!((1..=4).contains(&its_buckets));
        let before = t.len();
        let takes0 = t.buckets_ref().takes.get();
        t.forget_process_quiet(1, &mine);
        let visits = t.buckets_ref().takes.get() - takes0;
        assert_eq!(
            t.len(),
            before - 8,
            "exactly its eight sleepers left, {others} others stayed"
        );
        assert!(mine.is_empty());
        assert_eq!(
            visits, its_buckets,
            "{others} others: one visit to each bucket it had sleepers in (a sweep of the table is {n})"
        );
    }
}

/// A requeue chain longer than the 64 buckets a bit mask could name, and a sleeper that gave up after it: `leave` and `still_queued` find it where it is
/// (the set of destinations `moved_to` has no cap), and a full pass (`search_all`, the answer when the set of buckets cannot be had) finds it too.
#[test]
fn a_sleeper_moved_through_many_buckets_is_found_by_its_first_one() {
    let n = 4096;
    let t = FutexTable::new(LocalBuckets::with_buckets(n));
    let first = Key::private(1, 0x1000);
    let mark = t
        .enqueue_if(first, (1, ALL_BITS), 1, || true)
        .unwrap()
        .unwrap();
    // thirty chains of requeues from the key a sleeper is on to a key in a new bucket, so the bucket numbers a mask of 64 bits cannot hold are used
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
        let r = t.requeue((at, next), (0, 1), || true, |_| {}).unwrap();
        assert_eq!(r, Some((0, 1)));
        at = next;
    }
    assert!(seen.len() > 64);
    assert!(t.still_queued(first, mark, 1), "found, ninety buckets on");
    assert_eq!(t.leave_at(first, mark, 1), kcore::futex::Left::Moved);
    assert!(!t.still_queued(first, mark, 1));
    assert_eq!(t.len(), 0);
}
