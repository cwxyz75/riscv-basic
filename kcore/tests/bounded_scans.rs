//! ASF1 follow-up (as-scale-2, OD291, KW1): the two scans of a family's holds that were over the whole log or the whole subtree are bounded: the copy
//! log's look for a thread's own entry (`Vmos::take_copy_within`) and the stranger check (`Vmos::strangers_step`).
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, CopyTake, Vmos, COPY_SCAN_BUDGET};
use kcore::frame::FrameDb;
use kcore::job::{JobId, Jobs, Limits};
use kcore::pagetable::{PageTable, Perms};
use kcore::Mm;

const PAGE: u64 = 4096;
const BASE: u64 = 0x10_0000_0000;

/// A family whose copy log holds one entry for each of `n / 2` pages, written by thread 1 (the low half) and thread 2 (the high half), none coalescing.
fn logged(n: u64) -> Vmos {
    let mut mm = Mm {
        db: FrameDb::new(4000, 4000),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_n(2).unwrap();
    let root = vmos.create_in(&mut jobs, n, job).unwrap();
    let child = vmos
        .child_prepare(&mut jobs, root, 0, n, job, ChildMode::Private)
        .unwrap();
    vmos.child_attach(&mut jobs, child, root, 0, n, ChildMode::Private);
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    a.set_owner_fresh(1);
    a.map_region(&mut vmos, BASE, n, root, 0, Perms::RW)
        .unwrap();
    let mut c = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    c.set_owner_fresh(2);
    c.map_region(&mut vmos, BASE, n, child, 0, Perms::R)
        .unwrap();
    for p in 0..n {
        c.handle_fault(&mut mm, &mut vmos, &mut jobs, BASE + p * PAGE, Access::Read)
            .unwrap();
    }
    // (every other page, so that no entry coalesces: thread 1 logs the low half, thread 2 the high half)
    for p in (0..n).step_by(2) {
        vmos.set_logger(1 + p / (n / 2));
        a.handle_fault(
            &mut mm,
            &mut vmos,
            &mut jobs,
            BASE + p * PAGE,
            Access::Write,
        )
        .unwrap();
    }
    vmos
}

#[test]
fn a_threads_entries_are_found_in_steps_of_the_budget_and_none_is_missed() {
    let n = 1200;
    let mut vmos = logged(n);
    let total = vmos.copy_log_len();
    assert!(total as u64 > 4 * COPY_SCAN_BUDGET as u64, "log of {total}");
    let (mut cursor, mut got, mut steps) = (usize::MAX, 0usize, 0usize);
    loop {
        let before = vmos.copy_log_len();
        match vmos.take_copy_within(1, &mut cursor, COPY_SCAN_BUDGET) {
            CopyTake::Entry(..) => got += 1,
            CopyTake::More => steps += 1,
            CopyTake::None => break,
        }
        assert!(vmos.copy_log_len() <= before);
    }
    assert_eq!(got, total / 2, "every entry of thread 1");
    assert!(
        steps >= total / 2 / COPY_SCAN_BUDGET,
        "{steps} budget-sized steps for a log of {total}"
    );
    assert!(!vmos.has_copies_of(1));
    assert!(vmos.has_copies_of(2), "thread 2's entries stay");
}

#[test]
fn a_look_for_a_thread_with_no_entry_costs_the_budget_a_step() {
    let mut vmos = logged(600);
    let mut cursor = usize::MAX;
    assert_eq!(
        vmos.take_copy_within(9, &mut cursor, COPY_SCAN_BUDGET),
        CopyTake::More
    );
    assert_eq!(cursor, vmos.copy_log_len() - COPY_SCAN_BUDGET);
}

// ---- the stranger check ----

use common::Rng;
use kcore::aspace::{StrangerCursor, StrangerKey, Strangers, STRANGER_BUDGET};

/// A root of 16 pages with `k` PRIVATE children, each mapped (a window of it) by a space of its own: owner `10 + i` for child `i`; owners alternate
/// between two jobs. The jobs, the root, and the owners' jobs.
fn strangers_family(k: u64, seed: u64) -> (Vmos, u64, JobId, Vec<(u64, JobId)>) {
    let mut mm = Mm {
        db: FrameDb::new(4000, 4000),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let ja = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let jb = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_one().unwrap();
    let root = vmos.create_in(&mut jobs, 16, ja).unwrap();
    let mut rng = Rng::new(seed);
    let mut owners = Vec::new();
    for i in 0..k {
        vmos.reserve_n(2).unwrap();
        let c = vmos
            .child_prepare(&mut jobs, root, 0, 16, ja, ChildMode::Private)
            .unwrap();
        vmos.child_attach(&mut jobs, c, root, 0, 16, ChildMode::Private);
        // (most children are mapped by nobody; the owners that map are of job B rarely)
        if rng.chance(15) {
            let owner = 10 + i;
            let job = if rng.chance(20) { jb } else { ja };
            let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
            a.set_owner_fresh(owner);
            let first = rng.below(8);
            a.map_region(&mut vmos, BASE, 1 + rng.below(8), c, first, Perms::R)
                .unwrap();
            owners.push((owner, job));
            std::mem::forget(a);
        }
    }
    (vmos, root, ja, owners)
}

#[test]
fn the_stranger_check_in_steps_of_any_budget_answers_as_the_whole_one() {
    for seed in 0..6 {
        let (vmos, root, ja, owners) = strangers_family(300, seed);
        let job_of = |o: u64| owners.iter().find(|(w, _)| *w == o).map(|(_, j)| *j);
        let mut rng = Rng::new(seed + 100);
        for _ in 0..12 {
            let first = rng.below(16);
            let pages = 1 + rng.below(16 - first);
            let want = vmos.maps_other_job(root, first, pages, ja, &job_of);
            let key = StrangerKey {
                id: root,
                first,
                pages,
                job: ja,
            };
            for budget in [1usize, 2, 7, STRANGER_BUDGET] {
                let mut cur = StrangerCursor::default();
                let mut steps = 0;
                let got = loop {
                    match vmos.strangers_step(&key, &mut cur, budget, &job_of) {
                        Strangers::Found => break true,
                        Strangers::Clear => break false,
                        Strangers::More | Strangers::NoRoom => steps += 1,
                    }
                    assert!(steps < 1_000_000, "no progress");
                };
                assert_eq!(
                    got, want,
                    "seed {seed} window {first}+{pages} budget {budget}"
                );
            }
        }
    }
}

#[test]
fn the_stranger_check_of_a_large_family_is_kept_between_calls_and_each_call_is_bounded() {
    // (a family of 3000: over the direct look's nodes, so the slots are scanned)
    let (mut vmos, root, ja, owners) = strangers_family(3000, 9);
    let job_of = |o: u64| owners.iter().find(|(w, _)| *w == o).map(|(_, j)| *j);
    let want = vmos.maps_other_job(root, 0, 16, ja, &job_of);
    let key = StrangerKey {
        id: root,
        first: 0,
        pages: 16,
        job: ja,
    };
    let mut calls = 0usize;
    let got = loop {
        calls += 1;
        match vmos.strangers_check(&key, &job_of) {
            Strangers::Found => break true,
            Strangers::Clear => break false,
            Strangers::More => {}
            Strangers::NoRoom => panic!("no room"),
        }
        assert!(calls < 100_000);
    };
    assert_eq!(got, want);
    // (a family with no stranger is looked at to its end: budget-sized calls)
    let (mut vmos, root, ja, owners) = strangers_family(3000, 9);
    let all_a = |o: u64| owners.iter().find(|(w, _)| *w == o).map(|_| ja);
    let key = StrangerKey { id: root, ..key };
    let mut calls = 0usize;
    while vmos.strangers_check(&key, &all_a) == Strangers::More {
        calls += 1;
    }
    assert!(
        calls >= 3000 / STRANGER_BUDGET,
        "{calls} calls for a family of 3000 slots"
    );
    // (an answer ends the look: none is kept)
    let mut cur = StrangerCursor::default();
    assert_ne!(
        vmos.strangers_step(&key, &mut cur, 1, &job_of),
        Strangers::NoRoom
    );
}

/// The two holes the review found: a mapping a stranger makes behind the cursor in the calls between a look's parts, and a merge of an owner's regions behind
/// it, must start the look over (V1: the change the check admits comes with the call that answers Clear).
#[test]
fn a_look_started_over_by_a_mapping_made_behind_its_cursor_sees_it() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 4000),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let ja = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let jb = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_one().unwrap();
    let root = vmos.create_in(&mut jobs, 16, ja).unwrap();
    // (a family over the direct look's 64 nodes, so that the slots are scanned and the look is kept)
    for _ in 0..200 {
        vmos.reserve_n(2).unwrap();
        let c = vmos
            .child_prepare(&mut jobs, root, 0, 16, ja, ChildMode::Private)
            .unwrap();
        vmos.child_attach(&mut jobs, c, root, 0, 16, ChildMode::Private);
    }
    let job_of = |o: u64| Some(if o == 7 { jb } else { ja });
    let key = StrangerKey {
        id: root,
        first: 0,
        pages: 16,
        job: ja,
    };
    // (the first calls pass the root's slot with nothing mapped)
    assert_eq!(vmos.strangers_check(&key, &job_of), Strangers::More);
    assert_eq!(vmos.strangers_check(&key, &job_of), Strangers::More);
    // (a stranger maps the root now, behind the cursor)
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    a.set_owner_fresh(7);
    a.map_region(&mut vmos, BASE, 4, root, 0, Perms::R).unwrap();
    let mut r = Strangers::More;
    for _ in 0..1000 {
        r = vmos.strangers_check(&key, &job_of);
        if r != Strangers::More {
            break;
        }
    }
    assert_eq!(r, Strangers::Found, "the stranger's mapping was missed");
    std::mem::forget(a);
}
