//! KLIM13 (owner decision 2026-12-15, option A): the consumers of the unlink stack (`Jobs::unlink_pending`: the collector, and a creating call that was
//! refused) each pop one slot by a compare-and-swap of the head (with a pop count, so no ABA) and unlink it; no flag, no busy bit, no lock, no walk. Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test job_unlink_consumers
//! (`make os-models-ledger` runs it, and the negative control `fault-unlink-shared-consume`: the pop moves the head on by a store, so two consumers meet one slot). Without the cfg this file is empty.
//!
//! The models: dead jobs' slots on the stack, two consumers (in the second model a thread that frees more jobs meanwhile, in the third one that makes and frees jobs in the slots the consumers gave back: the ABA case of a pop, which only the pop count guards) racing. Every slot is
//! unlinked exactly once: the consumers' counts and a final drain sum to the number of dead jobs (a slot met twice counts twice), nothing is left on the
//! stack, the ledger's count of live jobs is back to the root's, and the slots given back are all different (a slot given twice would be taken twice).
#![cfg(shuttle)]

use kcore::job::{JobId, Jobs, Limits};
use shuttle::thread;

/// Make `n` children of the root and let go of the one use each holds: their records are freed, their slots wait on the stack.
fn dead_jobs(jobs: &Jobs, n: usize) -> Vec<JobId> {
    (0..n)
        .map(|_| jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap())
        .collect()
}

/// A consumer: calls with a budget of 16 (a creating call's) until it finds the stack empty. Returns how many slots it unlinked.
fn consume(jobs: &Jobs) -> usize {
    let mut total = 0;
    loop {
        let d = jobs.unlink_pending(16);
        if d == 0 {
            return total;
        }
        total += d;
    }
}

/// After all consumers are done: the rest (a consumer that met an empty stack while the other held its last slot stops early) is drained, and the sums and the
/// slots given back are as they should be.
fn check_exactly_once(jobs: &Jobs, unlinked: usize, expected: usize) {
    let rest = jobs.unlink_pending(usize::MAX);
    assert_eq!(
        unlinked + rest,
        expected,
        "every dead job's slot is unlinked exactly once"
    );
    assert!(!jobs.unlinks_pending(), "nothing is left on the stack");
    assert_eq!(jobs.live(), 1, "only the root is live");
    // (a slot given back twice would be taken twice)
    let mut seen = std::collections::HashSet::new();
    for _ in 0..expected {
        let j = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        assert!(
            seen.insert(j.index()),
            "slot {} was given back twice",
            j.index()
        );
    }
}

fn thousand() {
    const N: usize = 1000;
    let jobs = Jobs::with_capacity(1088);
    let ids = dead_jobs(&jobs, N);
    for &j in &ids {
        jobs.release(j);
    }
    assert!(jobs.unlinks_pending());
    let a = jobs.clone();
    let b = jobs.clone();
    let ta = thread::spawn(move || consume(&a));
    let tb = thread::spawn(move || consume(&b));
    let got = ta.join().unwrap() + tb.join().unwrap();
    check_exactly_once(&jobs, got, N);
}

/// Few slots, many schedules, and a third thread that frees jobs while the two consume (pushes racing the pops).
fn with_a_producer() {
    const N: usize = 6;
    let jobs = Jobs::new();
    let ids = dead_jobs(&jobs, N);
    for &j in &ids[..3] {
        jobs.release(j);
    }
    let late: Vec<JobId> = ids[3..].to_vec();
    let a = jobs.clone();
    let b = jobs.clone();
    let p = jobs.clone();
    let tp = thread::spawn(move || {
        for j in late {
            p.release(j);
        }
    });
    let ta = thread::spawn(move || consume(&a));
    let tb = thread::spawn(move || consume(&b));
    let got = ta.join().unwrap() + tb.join().unwrap();
    tp.join().unwrap();
    check_exactly_once(&jobs, got, N);
}

/// Slots come back and are freed again while the consumers run (the ABA case of a pop: a slot popped, unlinked, given back, made another job and freed,
/// so it is the head again with another link): a creator makes and frees jobs, taking the slots the consumers gave back.
fn with_slot_reuse() {
    let jobs = Jobs::with_capacity(64);
    let ids = dead_jobs(&jobs, 3);
    for &j in &ids {
        jobs.release(j);
    }
    let a = jobs.clone();
    let b = jobs.clone();
    let c = jobs.clone();
    let tp = thread::spawn(move || {
        let mut made = 0;
        for _ in 0..3 {
            if let Ok(j) = c.create(JobId::ROOT, Limits::UNLIMITED) {
                c.release(j);
                made += 1;
            }
        }
        made
    });
    let ta = thread::spawn(move || consume(&a));
    let tb = thread::spawn(move || consume(&b));
    let got = ta.join().unwrap() + tb.join().unwrap();
    let made = tp.join().unwrap();
    check_exactly_once(&jobs, got, 3 + made);
}

#[test]
fn a_slot_given_back_and_freed_again_is_unlinked_once_more() {
    shuttle::check_random(with_slot_reuse, 5000);
    shuttle::check_pct(with_slot_reuse, 5000, 3);
}

#[test]
fn two_consumers_over_a_thousand_dead_slots_unlink_each_once() {
    shuttle::check_random(thousand, 20);
    shuttle::check_pct(thousand, 20, 3);
}

#[test]
fn consumers_racing_producers_lose_and_repeat_no_slot() {
    shuttle::check_random(with_a_producer, 3000);
    shuttle::check_pct(with_a_producer, 3000, 3);
}
