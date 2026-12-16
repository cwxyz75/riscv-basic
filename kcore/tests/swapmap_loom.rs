//! KLIM7 follow-up: the clear/free look-back of the swap maps' summary tree (`kcore::swapmap`) under loom. Run with
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test swapmap_loom
//! (`make os-models-ledger` runs it and its negative control). Without the cfg this file is empty. Shuttle explores sequentially consistent schedules only, and the
//! look-back is a store-buffering pair (the clear's write of the summary bit then its look at the word under it; the free's write of the leaf bit then its look at
//! the summary bit), whose guarantee, that one of the two sees the other, is a `SeqCst` fence between each write and its look (`pair_fence`: the accesses' own `SeqCst` is not enough in loom's model, nor in the abstract one).
//!
//! The model: 128 slots (two leaf words and a root), full but for slot 100; a claim takes it (filling the word and clearing its summary bit) while a free of slot
//! 101 makes the word free again: whichever order, the next claim finds slot 101. The three-level case (4097 slots; the area is set up with `preset_all_used_but`, not claimed slot by
//! slot) has two claims fill two sibling leaf words while a free sets the path again: the restore's and the upper levels' fences.
//!
//! Negative control `fault-swap-summary-weak-order` (no `SeqCst` fence between a write of the pair and its look) must fail it.
#![cfg(loom)]

use kcore::swapmap::{Attached, HostStore, SwapMap};
use loom::{sync::Arc, thread};

fn slot(local: u64) -> u64 {
    1 << kcore::job::SWAP_AREA_SHIFT | local
}

#[test]
fn a_claim_against_a_free_of_a_words_last_bit() {
    // (the 128 claims that fill the area before the threads start are single-threaded steps that loom counts as branches)
    let mut b = loom::model::Builder::new();
    b.max_branches = 100_000;
    b.preemption_bound = Some(6);
    b.check(|| {
        let m = Arc::new(SwapMap::new(Box::new(HostStore::default())));
        assert_eq!(m.attach(1, 128, None), Attached::Ok);
        let all: Vec<u64> = (0..128).map(|_| m.alloc(1).unwrap()).collect();
        assert!(m.free(all[100]));
        let c = {
            let m = m.clone();
            thread::spawn(move || m.alloc(1))
        };
        let f = {
            let m = m.clone();
            let s = all[101];
            thread::spawn(move || m.free(s))
        };
        assert!(f.join().unwrap());
        assert_eq!(c.join().unwrap(), Some(slot(100)));
        assert_eq!(
            m.alloc(1),
            Some(slot(101)),
            "a slot is free and a claim answers None: the summary lost its bit"
        );
    });
}

/// Three levels: slots 0 and 64 (leaf words 0 and 1, under one word of the level above) are free and slot 1 is used; two claims take 0 and 64 while a free of slot 1
/// sets the path again. Whatever the order, the slot left free is found and the summary agrees with the words.
#[test]
fn two_claims_against_a_free_in_a_three_level_area() {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(2);
    b.check(|| {
        let m = Arc::new(SwapMap::new(Box::new(HostStore::default())));
        assert_eq!(m.attach(1, 4097, None), Attached::Ok);
        m.preset_all_used_but(1, &[0, 64]);
        let claims: Vec<_> = (0..2)
            .map(|_| {
                let m = m.clone();
                thread::spawn(move || m.alloc(1))
            })
            .collect();
        let f = {
            let m = m.clone();
            thread::spawn(move || m.free(slot(1)))
        };
        assert!(f.join().unwrap());
        for c in claims {
            assert!(c.join().unwrap().is_some());
        }
        assert!(
            m.alloc(1).is_some(),
            "a slot is free and a claim answers None: a summary bit above was lost"
        );
        assert_eq!(m.alloc(1), None);
    });
}
