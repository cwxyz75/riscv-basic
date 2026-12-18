//! AVR3 (OD416): the sequencer of a long read, `svc::aread::Plan`. A read of any length is a sequence of requests of at most `MAX_MSG_BYTES`, one outstanding at a time,
//! covering the range exactly once and in order; a failure ends it with that outcome and no further request; and what a step does and holds does not depend on the length.
use abi::limits::MAX_MSG_BYTES;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use svc::aread::{Plan, Step};

/// Counts the allocations of the calling thread (the tests run on threads of their own, and each reads its own count around its drive).
struct Counting;
thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}
#[global_allocator]
static A: Counting = Counting;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const NINE_MIB: u64 = 9 << 20;

/// Drive a plan to its end with a fake kernel that completes each request at once with `outcome_at(request index)`; `(requests in order, the last step)`.
fn drive(plan: &mut Plan, mut outcome_at: impl FnMut(usize) -> i32) -> (Vec<(u64, u64)>, Step) {
    let mut reqs = Vec::new();
    loop {
        match plan.poll() {
            Step::Issue { offset, len } => {
                // one outstanding: asking again before the completion is told to wait, never given a second request
                assert_eq!(plan.poll(), Step::Wait, "a second request while one is out");
                assert_eq!(plan.poll(), Step::Wait);
                reqs.push((offset, len));
                let outcome = outcome_at(reqs.len() - 1);
                plan.complete(outcome, if outcome == 0 { len as usize } else { 0 });
            }
            Step::Wait => panic!("a wait with nothing outstanding"),
            last @ (Step::Done | Step::Failed(_)) => return (reqs, last),
        }
    }
}

#[test]
fn requests_cover_the_range_once_in_order_each_within_the_limit() {
    for seed in 1..=400u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let offset = rng.below(NINE_MIB);
        let len = match seed % 4 {
            0 => rng.below(MAX_MSG_BYTES as u64 + 2),
            1 => ((rng.below(4) + 1) * MAX_MSG_BYTES as u64 + rng.below(3)).saturating_sub(1),
            _ => rng.below(NINE_MIB),
        };
        let mut plan = Plan::new(offset, len).unwrap();
        let (reqs, last) = drive(&mut plan, |_| 0);
        assert_eq!(last, Step::Done, "seed {seed}");
        let mut at = offset;
        for &(o, l) in &reqs {
            assert_eq!(o, at, "seed {seed}: in order, with no gap and no overlap");
            assert!(l >= 1 && l <= MAX_MSG_BYTES as u64, "seed {seed}: {l}");
            at += l;
        }
        assert_eq!(at, offset + len, "seed {seed}: the range exactly");
        assert_eq!(
            reqs.len() as u64,
            len.div_ceil(MAX_MSG_BYTES as u64),
            "seed {seed}: no more requests than the range needs"
        );
        // done stays done
        assert_eq!(plan.poll(), Step::Done);
    }
}

#[test]
fn an_empty_range_and_an_overflowing_one() {
    let mut p = Plan::new(5, 0).unwrap();
    assert_eq!(p.poll(), Step::Done);
    assert!(Plan::new(u64::MAX, 1).is_none());
    assert!(Plan::new(1, u64::MAX).is_none());
    assert!(Plan::new(u64::MAX, 0).is_some());
}

#[test]
fn a_failure_ends_the_plan_with_its_outcome_and_no_further_request() {
    for seed in 1..=200u64 {
        let mut rng = Rng(seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1);
        let offset = rng.below(NINE_MIB);
        let len = MAX_MSG_BYTES as u64 + 1 + rng.below(NINE_MIB);
        let total = len.div_ceil(MAX_MSG_BYTES as u64) as usize;
        let at = rng.below(total as u64) as usize;
        let outcome = -(1 + rng.below(30) as i32);
        let mut plan = Plan::new(offset, len).unwrap();
        let (reqs, last) = drive(&mut plan, |i| if i == at { outcome } else { 0 });
        assert_eq!(last, Step::Failed(outcome), "seed {seed}");
        assert_eq!(reqs.len(), at + 1, "seed {seed}: none after the failed one");
        assert_eq!(plan.poll(), Step::Failed(outcome), "failed stays failed");
        plan.complete(0, 1);
        assert_eq!(
            plan.poll(),
            Step::Failed(outcome),
            "a stray completion changes nothing"
        );
    }
}

#[test]
fn a_short_answer_is_a_failure() {
    let mut plan = Plan::new(0, 100).unwrap();
    let Step::Issue { len, .. } = plan.poll() else {
        panic!()
    };
    plan.complete(0, len as usize - 1);
    assert!(matches!(plan.poll(), Step::Failed(c) if c != 0));
}

#[test]
fn a_completion_with_nothing_outstanding_is_a_failure_not_a_second_request() {
    let mut plan = Plan::new(0, 3 * MAX_MSG_BYTES as u64).unwrap();
    plan.complete(0, 1);
    assert!(matches!(plan.poll(), Step::Failed(c) if c != 0));
}

/// What a step does does not depend on the length: no allocation at all (the plan is a few words), the same number of steps per request for 64 KiB and for 8 MiB, and the
/// plan's own size is one value.
#[test]
fn a_step_costs_the_same_at_64_kib_and_at_8_mib_and_allocates_nothing() {
    let mut per_request = Vec::new();
    for len in [64u64 << 10, 8 << 20] {
        let mut plan = Plan::new(4096, len).unwrap();
        let before = ALLOCS.with(|c| c.get());
        let mut calls = 0u64;
        let mut requests = 0u64;
        loop {
            calls += 1;
            match plan.poll() {
                Step::Issue { len, .. } => {
                    requests += 1;
                    calls += 1;
                    plan.complete(0, len as usize);
                }
                Step::Done => break,
                other => panic!("{other:?}"),
            }
        }
        let after = ALLOCS.with(|c| c.get());
        assert_eq!(after, before, "{len}: the plan allocated");
        assert_eq!(requests, len / MAX_MSG_BYTES as u64);
        // (every request is one poll and one completion, and the end one poll: two calls a request, whatever the length)
        per_request.push((calls - 1) as f64 / requests as f64);
    }
    assert_eq!(per_request, vec![2.0, 2.0], "calls per request");
    assert!(std::mem::size_of::<Plan>() <= 32);
}
