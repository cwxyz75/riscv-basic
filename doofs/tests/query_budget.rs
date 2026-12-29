//! IOL2 step 5a (owner, 2026-12-16): a query does a bounded amount of work per call and says where to carry on. One call examines at most
//! `QUERY_BUDGET` steps (index entries examined plus parent-walk steps; `Fs::steps()` counts them), and a call that spends it answers the
//! hits so far with `more` and a resume cursor. Written first, as the step counts of KLIM12 were: two sizes, and the work of the big
//! one is the same per call, not larger.

use doofs::attrs::QUERY_BUDGET;
use doofs::{Fs, Term};
use fsfmt::{mkfs, mount, MemDevice};
use memfs::Limits;

fn limits() -> Limits {
    doofs::limits_for_volume(1 << 16)
}

fn fs(blocks: u64) -> Fs<MemDevice> {
    let mut d = MemDevice::new(blocks);
    mkfs(&mut d, [7; 16], "budget").unwrap();
    Fs::open(mount(d).unwrap(), limits()).unwrap()
}

/// Every file has the size 0, so every file is in the built-in `size` index under the key 0: "tagged" nodes are the files.
fn zero() -> Term<'static> {
    Term::Eq(&[0; 8])
}

/// Page to the end from `dir` (at most `max` hits a page), following the resume cursor or the last hit; the hits' ids, the number of
/// calls and the most steps one call took.
fn all(f: &mut Fs<MemDevice>, dir: u64, max: usize) -> (Vec<u64>, usize, u64) {
    let (mut ids, mut calls, mut worst) = (Vec::new(), 0, 0);
    let mut after: Option<(Vec<u8>, u64)> = None;
    loop {
        let before = f.steps();
        let r = f
            .query(
                dir,
                b"size",
                &zero(),
                after.as_ref().map(|(k, i)| (k.as_slice(), *i)),
                max,
            )
            .unwrap();
        calls += 1;
        worst = worst.max(f.steps() - before);
        ids.extend(r.hits.iter().map(|h| h.id));
        if !r.more {
            assert!(r.resume.is_none(), "a finished query has no cursor");
            return (ids, calls, worst);
        }
        after = r
            .resume
            .as_ref()
            .map(|(k, i)| (k.to_vec(), *i))
            .or_else(|| r.hits.last().map(|h| (h.key.to_vec(), h.id)));
        assert!(after.is_some(), "a page that goes on says where");
        assert!(calls < 1000, "paging does not end");
    }
}

#[test]
fn a_call_over_a_big_volume_stops_at_its_budget_and_paging_finds_the_one_hit() {
    let mut f = fs(30_000);
    let elsewhere = f.mkdir(0, b"elsewhere").unwrap();
    for i in 0..20_000u32 {
        f.create_file(elsewhere, format!("f{i}").as_bytes())
            .unwrap();
    }
    let dir = f.mkdir(0, b"dir").unwrap();
    let one = f.create_file(dir, b"one").unwrap();
    // one call: at most the budget, `more` and a cursor, and no hit yet (it is the last in the key order)
    let before = f.steps();
    let r = f.query(dir, b"size", &zero(), None, 1000).unwrap();
    let steps = f.steps() - before;
    assert!(steps <= QUERY_BUDGET as u64, "{steps} steps in one call");
    assert!(
        steps > QUERY_BUDGET as u64 / 2,
        "it did the work it could: {steps}"
    );
    assert!(
        r.more && r.resume.is_some(),
        "a spent budget says more, with a cursor"
    );
    assert!(r.hits.is_empty());
    // paging with the cursor finds exactly the one hit
    let (ids, calls, worst) = all(&mut f, dir, 1000);
    assert_eq!(ids, vec![one]);
    assert!(
        calls >= 4,
        "20,000 entries at 3 steps each are several calls: {calls}"
    );
    assert!(worst <= QUERY_BUDGET as u64, "{worst} steps in a call");
    // from the root every file is a hit: all of them come, once each, across the pages
    let (ids, _, worst) = all(&mut f, 0, 1000);
    assert_eq!(ids.len(), 20_001, "every file but nothing else");
    assert!(worst <= QUERY_BUDGET as u64);
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), ids.len(), "none twice");
}

#[test]
fn the_same_call_on_a_small_volume_takes_no_more_than_the_budget() {
    let mut f = fs(4000);
    let elsewhere = f.mkdir(0, b"elsewhere").unwrap();
    for i in 0..2000u32 {
        f.create_file(elsewhere, format!("f{i}").as_bytes())
            .unwrap();
    }
    let dir = f.mkdir(0, b"dir").unwrap();
    let one = f.create_file(dir, b"one").unwrap();
    let before = f.steps();
    let r = f.query(dir, b"size", &zero(), None, 1000).unwrap();
    let steps = f.steps() - before;
    assert!(steps <= QUERY_BUDGET as u64, "{steps} steps");
    assert!(!r.more && r.resume.is_none(), "all of it in one call");
    assert_eq!(r.hits.iter().map(|h| h.id).collect::<Vec<_>>(), vec![one]);
}

/// The budget counts the parent walks too: files at the bottom of a chain of 600 directories take 600 steps each to place, so a call
/// reaches only some of them, stops between two (the one it could not finish is asked for again), and paging finds all of them.
#[test]
fn parent_walk_steps_count_against_the_budget() {
    let mut f = fs(3000);
    let top = f.mkdir(0, b"c").unwrap();
    let mut at = top;
    for _ in 0..600 {
        at = f.mkdir(at, b"c").unwrap();
    }
    let files: Vec<u64> = (0..60)
        .map(|i| f.create_file(at, format!("f{i}").as_bytes()).unwrap())
        .collect();
    let before = f.steps();
    let r = f.query(top, b"size", &zero(), None, 1000).unwrap();
    let steps = f.steps() - before;
    assert!(steps <= QUERY_BUDGET as u64, "{steps} steps");
    assert!(r.more && r.resume.is_some());
    assert!(
        !r.hits.is_empty() && r.hits.len() < 60,
        "{} hits in the first call",
        r.hits.len()
    );
    let (mut ids, calls, worst) = all(&mut f, top, 1000);
    assert!(calls >= 2 && worst <= QUERY_BUDGET as u64);
    ids.sort_unstable();
    assert_eq!(ids, files, "every file once");
}

/// A call always finishes its first walk (so that it makes progress, even if one walk were longer than the budget): paging never stalls,
/// each call's resume cursor is past the last one's.
#[test]
fn the_cursor_always_moves_forward() {
    let mut f = fs(3000);
    let top = f.mkdir(0, b"c").unwrap();
    let mut at = top;
    for _ in 0..600 {
        at = f.mkdir(at, b"c").unwrap();
    }
    for i in 0..60 {
        f.create_file(at, format!("f{i}").as_bytes()).unwrap();
    }
    let mut after: Option<(Vec<u8>, u64)> = None;
    let mut last: Option<(Vec<u8>, u64)> = None;
    for _ in 0..100 {
        let r = f
            .query(
                top,
                b"size",
                &zero(),
                after.as_ref().map(|(k, i)| (k.as_slice(), *i)),
                1000,
            )
            .unwrap();
        if !r.more {
            return;
        }
        let cursor = r
            .resume
            .as_ref()
            .map(|(k, i)| (k.to_vec(), *i))
            .expect("the budget stopped it");
        assert!(
            last.as_ref().is_none_or(|l| *l < cursor),
            "the cursor moved"
        );
        last = Some(cursor.clone());
        after = Some(cursor);
    }
    panic!("paging did not end");
}

/// A walk longer than the whole budget (a chain of 16,500 directories, two files at the bottom): each call finishes its first walk, so it
/// finds one hit, spends the budget and goes on with a cursor that moves; paging finds both. Without that rule the files could never be found.
#[test]
fn a_walk_longer_than_the_budget_is_still_finished_by_the_first_entry() {
    let mut f = fs(40_000);
    let top = f.mkdir(0, b"c").unwrap();
    let mut at = top;
    for _ in 0..(QUERY_BUDGET + 500) {
        at = f.mkdir(at, b"c").unwrap();
    }
    let files = [
        f.create_file(at, b"a").unwrap(),
        f.create_file(at, b"b").unwrap(),
    ];
    let r = f.query(top, b"size", &zero(), None, 1000).unwrap();
    assert_eq!(r.hits.len(), 1, "the first walk is finished");
    assert!(r.more && r.resume.is_some());
    let (mut ids, calls, _) = all(&mut f, top, 1000);
    ids.sort_unstable();
    assert_eq!(ids, files);
    assert!(calls >= 2);
}
