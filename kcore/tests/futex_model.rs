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

use kcore::futex::{key_of, FutexTable, Key, LocalBuckets, Mapped, ALL_BITS};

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
        Key::shared(1 + rng.below(3), rng.below(4) * 4)
    }
}

/// What a sleeper of the harness remembers about its wait: the key it queued on and the mark `enqueue_if` gave it. A requeue moves it without telling it, so
/// the key it holds goes stale, which is the case `still_queued` and `leave` are for.
#[derive(Clone, Copy)]
struct Held {
    key: Key,
    mark: u64,
}

#[test]
fn shared_keys_bitsets_and_requeue_agree_with_the_reference() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed ^ 0x0f4);
        let t = FutexTable::new(LocalBuckets::new());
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
                    let pid = 1 + rng.below(3);
                    let mask = [1, 2, 3, 4, ALL_BITS][rng.below(5) as usize];
                    let mark = t
                        .enqueue_if(key, (pid, mask), who, || true)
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
                        .filter(|e| e.key.pid() == Some(pid) || (e.key.is_shared() && e.pid == pid))
                        .map(|e| e.who)
                        .collect();
                    model.retain(|e| !want.contains(&e.who));
                    if rng.below(2) == 0 {
                        let mut got = t.forget_process(pid);
                        want.sort();
                        got.sort();
                        assert_eq!(got, want, "{ctx}");
                    } else {
                        t.forget_process_quiet(pid);
                    }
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
            // the index of a process's shared sleepers has exactly those of the model, summed over the buckets
            for pid in 1..=3u64 {
                let mut indexed = 0;
                t.for_each_bucket(|f| indexed += f.shared_indexed(pid));
                let want = model
                    .iter()
                    .filter(|e| e.key.is_shared() && e.pid == pid)
                    .count();
                assert_eq!(indexed, want, "{ctx}: the index of process {pid}");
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
        vmo: 9,
        vmo_page: 2,
        start: 0x4000_0000,
    };
    let b = Mapped {
        vmo: 9,
        vmo_page: 0,
        start: 0x7000_0000,
    };
    let ka = key_of(true, 3, 0x4000_0040, &a);
    let kb = key_of(true, 5, 0x7000_2040, &b);
    assert_eq!(ka, Key::shared(9, 0x2040));
    assert_eq!(ka, kb, "the same word through two mappings");
    // a private futex is its process's: the same words are two futexes, and neither is the shared one
    let pa = key_of(false, 3, 0x4000_0040, &a);
    let pb = key_of(false, 5, 0x7000_2040, &b);
    assert!(pa != pb && pa != ka && pb != kb);
    // numbers that coincide with a private key's do not make a shared key meet it
    assert!(Key::private(9, 0x2040) != Key::shared(9, 0x2040));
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

/// A bitset wake leaves the sleepers it does not name asleep and in their order; the plain wake is every bit.
#[test]
fn a_bitset_wake_names_its_sleepers() {
    let t = FutexTable::new(LocalBuckets::new());
    let k = Key::shared(4, 0x10);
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
