//! The `ran_on` mask race (OD158 (1), TLB2, SCHED-SMP-SPEC 3.10) under the concurrency checkers. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test ran_on_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test ran_on_concurrency
//! (`make os-test` does both). Without either cfg this file is empty.
//!
//! The race is a store-buffering shape. A hart installing the address space **notes** itself in `ran_on` and then walks the table (its translations are
//! cached from that point); the unmapper **clears the entry** and then reads `ran_on` to see whom to flush. Either the unmapper sees the hart's bit
//! (and flushes it, whatever it cached), or the hart's walk happens after the clear and caches nothing stale. The forbidden outcome is both at once:
//! the hart cached the old entry **and** the unmapper did not see its bit. The two program orders are what keep it out, so each has a mutation that must
//! be caught: the hart walking before it notes itself, and the unmapper reading the set before it clears the entry.
#![cfg(any(loom, shuttle))]

use kcore::harts::HartSet;
use kcore::ranon::{targets, RanOn};
use kcore::sync::{AtomicU64, Ordering};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, thread};

/// The hart that unmaps (index 0). The installers are named by each case: one in the first word of the set (index 1) and, from KSC5 (OD279), one in the second (index 65 of
/// 66 harts), alone and together, so that the protocol is checked with a set that spans two words, where an installer's bit and the unmapper's read of it are in a word of
/// their own.
const UNMAPPER: usize = 0;

#[derive(Clone, Copy, PartialEq)]
enum Order {
    /// What the kernel does: note, then walk; clear, then read the set.
    Right,
    /// Mutation: the hart's walk comes before it notes itself (the bit set after `satp` was loaded).
    WalkThenNote,
    /// Mutation: the unmapper reads the set before it clears the entry.
    ReadThenClear,
}

/// One round of the race, with one installing hart for each index in `installers` (of `harts` harts). The entry is 1 (mapped) until the unmapper clears it; what an
/// installer's walk reads is what its TLB holds.
fn race(order: Order, harts: usize, installers: &'static [usize]) {
    let ran = Arc::new(RanOn::new(harts));
    let entry = Arc::new(AtomicU64::new(1));
    let cached: Arc<Vec<AtomicU64>> =
        Arc::new(installers.iter().map(|_| AtomicU64::new(0)).collect());
    let threads: Vec<_> = installers
        .iter()
        .enumerate()
        .map(|(k, &installer)| {
            let (ran, entry, cached) = (ran.clone(), entry.clone(), cached.clone());
            thread::spawn(move || {
                if order == Order::WalkThenNote {
                    cached[k].store(entry.load(Ordering::Relaxed), Ordering::Relaxed);
                    ran.note(installer);
                } else {
                    ran.note(installer);
                    cached[k].store(entry.load(Ordering::Relaxed), Ordering::Relaxed);
                }
            })
        })
        .collect();
    let set = if order == Order::ReadThenClear {
        let set = ran.peek();
        entry.store(0, Ordering::Relaxed);
        set
    } else {
        entry.store(0, Ordering::Relaxed);
        ran.targets_after_change()
    };
    for t in threads {
        t.join().unwrap();
    }
    let reached = targets(&set, &HartSet::full(harts), UNMAPPER);
    for (k, &installer) in installers.iter().enumerate() {
        let stale = cached[k].load(Ordering::Relaxed) == 1;
        assert!(
            !stale || reached.contains(installer),
            "hart {installer} cached the entry the unmapper cleared, and was not in the set it read: a stale translation"
        );
    }
}

/// The cases: (harts, the installing harts).
const CASES: [(usize, &[usize]); 3] = [(2, &[1]), (66, &[65]), (66, &[1, 65])];

fn explore_case(order: Order, harts: usize, installers: &'static [usize]) {
    #[cfg(loom)]
    loom::model(move || race(order, harts, installers));
    #[cfg(shuttle)]
    shuttle::check_random(move || race(order, harts, installers), 5000);
}

fn explore(order: Order) {
    for (harts, installers) in CASES {
        explore_case(order, harts, installers);
    }
}

/// What the model said about a broken order in every case: each case, the one with the installer in the second word included, must catch it.
fn caught(order: Order) -> Vec<String> {
    CASES
        .iter()
        .map(|&(harts, installers)| {
            let payload = std::panic::catch_unwind(|| explore_case(order, harts, installers))
                .expect_err("the broken order was not caught by the model");
            payload
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default()
        })
        .collect()
}

#[test]
fn a_hart_that_notes_before_it_walks_is_flushed_when_it_cached_the_entry() {
    explore(Order::Right);
}

#[test]
fn a_hart_that_walks_before_it_notes_itself_is_caught() {
    for msg in caught(Order::WalkThenNote) {
        assert!(
            msg.contains("stale translation"),
            "caught by another panic: {msg}"
        );
    }
}

#[test]
fn an_unmapper_that_reads_the_set_before_it_clears_the_entry_is_caught() {
    for msg in caught(Order::ReadThenClear) {
        assert!(
            msg.contains("stale translation"),
            "caught by another panic: {msg}"
        );
    }
}

/// OLF2: two threads of one process return to user mode on two harts with no lock, each with a tag of its own (one refreshed the space's after the other
/// read it), while the space's set holds an ASID already: both note theirs, and no ASID is lost, so a flush by ASID names every one a hart may run under.
fn two_installs_race() {
    use kcore::asid::{AsTag, AsidSet};
    let set = Arc::new(AsidSet::new());
    set.note(AsTag { asid: 1, gen: 1 });
    let threads: Vec<_> = [AsTag { asid: 2, gen: 2 }, AsTag { asid: 3, gen: 2 }]
        .into_iter()
        .map(|tag| {
            let set = set.clone();
            thread::spawn(move || set.note(tag))
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let got = set.snapshot_after_change();
    for asid in 1..=3u16 {
        assert!(
            got.asids().contains(&asid),
            "ASID {asid} was lost from the set: {:?}",
            got.asids()
        );
    }
}

#[test]
fn two_installs_of_new_tags_lose_no_asid() {
    #[cfg(loom)]
    loom::model(two_installs_race);
    #[cfg(shuttle)]
    shuttle::check_random(two_installs_race, 5000);
}

/// OLF2: the set's two writers with no lock, two installs and a prune. Harts 0 to 2; `ran` is the space's `ran_on` (a bit a hart) and `seen` each hart's
/// `asid_seen` (the generation it last flushed for). Hart 0 ran the space long ago and has flushed for generation 4, as hart 2 has (hart 1 has not); harts 1 and 2 install a tag each
/// (bit first, then `note`, then the flush of a newer generation) while hart 0 prunes (`trap::install_token_of`). Afterwards every ASID a hart installed
/// and runs under is in the set.
fn installs_against_a_prune(before: &'static [(u16, u64)], installs: [(u16, u64); 2]) {
    use kcore::asid::{AsTag, AsidSet};
    let set = Arc::new(AsidSet::new());
    for &(asid, gen) in before {
        set.note(AsTag { asid, gen });
    }
    let ran = Arc::new(AtomicU64::new(1));
    let seen: Arc<[AtomicU64; 3]> = Arc::new([4, 0, 4].map(AtomicU64::new));
    let threads: Vec<_> = installs
        .into_iter()
        .zip(1usize..)
        .map(|((asid, gen), hart)| {
            let (set, ran, seen) = (set.clone(), ran.clone(), seen.clone());
            thread::spawn(move || {
                ran.fetch_or(1 << hart, Ordering::SeqCst);
                set.note(AsTag { asid, gen });
                seen[hart].store(gen, Ordering::Relaxed);
            })
        })
        .collect();
    // (a thread of its own, so that the model is free to run any of the three first)
    let pruner = {
        let (set, ran, seen) = (set.clone(), ran.clone(), seen.clone());
        thread::spawn(move || {
            set.prune(|gen| {
                let ran = ran.load(Ordering::SeqCst);
                (0..3).all(|h| ran & (1 << h) == 0 || seen[h].load(Ordering::Relaxed) > gen)
            });
        })
    };
    pruner.join().unwrap();
    for t in threads {
        t.join().unwrap();
    }
    let got = set.snapshot_after_change();
    for (asid, _) in installs {
        assert!(
            got.asids().contains(&asid) || got.overflow(),
            "ASID {asid} was lost from the set: {:?}",
            got.asids()
        );
    }
}

/// An install of the tag that is current (it writes nothing) beside one that replaces it: the prune must not drop the replaced ASID out of the old
/// ones while it is still current.
fn a_prune_beside_an_install_of_the_current_tag() {
    installs_against_a_prune(&[(1, 1)], [(1, 1), (2, 4)]);
}

/// The set holds ASID 2 as the current one and among the old ones, and ASID 1 among the old ones: installs of 1 and then 2 change no ASID in the old
/// word, only its count, and a prune that looked before them must not take 1 out.
fn a_prune_beside_installs_of_tags_already_held() {
    installs_against_a_prune(&[(1, 2), (2, 2), (1, 2), (2, 2)], [(1, 2), (3, 4)]);
}

fn explore_prune(f: fn()) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(f);
    }
    #[cfg(shuttle)]
    shuttle::check_random(f, 20000);
}

#[test]
fn a_prune_beside_two_installs_loses_no_asid() {
    explore_prune(a_prune_beside_an_install_of_the_current_tag);
    explore_prune(a_prune_beside_installs_of_tags_already_held);
}
