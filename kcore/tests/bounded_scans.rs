//! ASF1 follow-up (as-scale-2, OD291, KW1): the two scans of a family's holds that were over the whole log or the whole subtree are bounded: the copy
//! log's look for a thread's own entry (`Vmos::take_copy`: by thread since VID3) and the stranger check (`Vmos::strangers_step`).
mod common;
use common::FakeMem;
use kcore::aspace::{Access, AddressSpace, ChildMode, Vmos};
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
    let root = vmos
        .create_in(&mut jobs, n, job, vmos.host_uids(1))
        .unwrap();
    let child = vmos
        .child_prepare(
            &mut jobs,
            root.id,
            0,
            n,
            job,
            ChildMode::Private,
            vmos.host_uids(2),
        )
        .unwrap();
    vmos.child_attach(&mut jobs, child.id, root.id, 0, n, ChildMode::Private);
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
fn a_threads_entries_are_taken_by_thread_and_none_is_missed() {
    let n = 1200;
    let mut vmos = logged(n);
    let total = vmos.copy_log_len();
    assert!(total > 500, "log of {total}");
    assert_eq!(vmos.copy_log_threads(), 2);
    let mut got = 0usize;
    while vmos.take_copy(1).is_some() {
        got += 1;
    }
    assert_eq!(got, total / 2, "every entry of thread 1");
    assert!(!vmos.has_copies_of(1));
    assert!(vmos.has_copies_of(2), "thread 2's entries stay");
    assert_eq!(vmos.copy_log_len(), total - got);
}

#[test]
fn a_look_for_a_thread_with_no_entry_finds_none() {
    let mut vmos = logged(600);
    let total = vmos.copy_log_len();
    assert_eq!(vmos.take_copy(9), None);
    assert!(!vmos.has_copies_of(9));
    assert_eq!(vmos.copy_log_len(), total, "nothing was taken");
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
    let root = vmos
        .create_in(&mut jobs, 16, ja, vmos.host_uids(1))
        .unwrap();
    let mut rng = Rng::new(seed);
    let mut owners = Vec::new();
    for i in 0..k {
        vmos.reserve_n(2).unwrap();
        let c = vmos
            .child_prepare(
                &mut jobs,
                root.id,
                0,
                16,
                ja,
                ChildMode::Private,
                vmos.host_uids(2),
            )
            .unwrap();
        vmos.child_attach(&mut jobs, c.id, root.id, 0, 16, ChildMode::Private);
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
    (vmos, root.id, ja, owners)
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
                id: vmos.vr(root),
                first,
                pages,
                job: ja,
                plain: false,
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
        id: vmos.vr(root),
        first: 0,
        pages: 16,
        job: ja,
        plain: false,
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
    let key = StrangerKey {
        id: vmos.vr(root),
        ..key
    };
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

/// KW1: a call of the stranger check does at most `budget + 2` units (a unit spent is checked before it is spent; the entry of a node can overshoot by one), at
/// both sizes of the family, and the whole look costs about its nodes: 3 units a node at most (entered or moved to, the entry, the link climbed).
#[test]
fn a_stranger_look_costs_units_a_node_and_no_call_more_than_its_budget_at_two_sizes() {
    let mut totals = Vec::new();
    for k in [10u64, 1000] {
        let (vmos, root, ja, owners) = strangers_family(k, 3);
        let all_a = |o: u64| owners.iter().find(|(w, _)| *w == o).map(|_| ja);
        let key = StrangerKey {
            id: vmos.vr(root),
            first: 0,
            pages: 16,
            job: ja,
            plain: false,
        };
        let mut cur = StrangerCursor::default();
        let (mut worst, mut last) = (0u64, 0u64);
        loop {
            let r = vmos.strangers_step(&key, &mut cur, STRANGER_BUDGET, &all_a);
            worst = worst.max(cur.work() - last);
            last = cur.work();
            match r {
                Strangers::More => {}
                Strangers::Clear => break,
                other => panic!("{other:?}"),
            }
        }
        eprintln!("stranger look over {k} children: worst call {worst}, total {last}");
        assert!(
            worst <= STRANGER_BUDGET as u64 + 2,
            "{k}: a call did {worst}"
        );
        assert!(last <= 3 * k + 8, "{k}: {last} units");
        assert!(last >= k, "{k}: {last} units is too few");
        totals.push(last);
    }
    assert!(
        totals[1] >= totals[0] * 50,
        "the big look is the whole family: {totals:?}"
    );
}

// ---- looks that survive concurrent changes (ASF1 follow-up, OD292) ----

/// A root of 16 pages with `k` PRIVATE children and no mapping, in job `ja`; and the job `jb` of strangers.
fn bare_family(k: u64) -> (Vmos, Jobs, u64, JobId, JobId) {
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let ja = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let jb = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_one().unwrap();
    let root = vmos
        .create_in(&mut jobs, 16, ja, vmos.host_uids(1))
        .unwrap();
    for _ in 0..k {
        vmos.reserve_n(2).unwrap();
        let c = vmos
            .child_prepare(
                &mut jobs,
                root.id,
                0,
                16,
                ja,
                ChildMode::Private,
                vmos.host_uids(2),
            )
            .unwrap();
        vmos.child_attach(&mut jobs, c.id, root.id, 0, 16, ChildMode::Private);
    }
    (vmos, jobs, root.id, ja, jb)
}

fn key_of(root: kcore::aspace::VmoRef, ja: JobId, first: u64) -> StrangerKey {
    StrangerKey {
        id: root,
        first,
        pages: 1,
        job: ja,
        plain: false,
    }
}

/// A space of job `job` and owner `owner` (metered to it, as a process's is) mapping page `page` of `vmo`.
fn mapper(
    mm: &mut Mm<FakeMem>,
    vmos: &mut Vmos,
    jobs: &mut Jobs,
    (owner, job): (u64, JobId),
    (vmo, page): (u64, u64),
) -> AddressSpace {
    let mut a = AddressSpace::new(PageTable::new(mm).unwrap());
    a.set_owner_fresh(owner);
    a.set_meter(job);
    a.reserve_regions(jobs, 1).unwrap();
    a.map_region(vmos, BASE, 1, vmos.vr(vmo), page, Perms::R)
        .unwrap();
    a
}

/// Churn while a look runs: between every call a space of the family's own job maps (the stream of mappings that made OD291's look start over without
/// end). The look is done in at most slots / budget + a few calls; with the control (`looks_restart_on_change`) it never is.
fn churned_look(restart: bool) -> Option<usize> {
    let mut mm = Mm {
        db: FrameDb::new(4000, 4000),
        mem: FakeMem::default(),
    };
    let (mut vmos, mut jobs, root, ja, _jb) = bare_family(300);
    let job_of = |_: u64| Some(ja);
    if restart {
        vmos.looks_restart_on_change(true);
    }
    let key = key_of(vmos.vr(root), ja, 3);
    let bound = 300 / STRANGER_BUDGET + 2;
    let mut keep = Vec::new();
    for call in 1..=bound * 4 {
        match vmos.strangers_check(&key, &job_of) {
            Strangers::Clear => return Some(call),
            Strangers::Found => panic!("no stranger maps"),
            Strangers::More => {}
            Strangers::NoRoom => panic!("no room"),
        }
        // (a mapping by the family's own job, behind the cursor, between the calls)
        keep.push(mapper(
            &mut mm,
            &mut vmos,
            &mut jobs,
            (100 + call as u64, ja),
            (root, 8),
        ));
    }
    std::mem::forget(keep);
    None
}

#[test]
fn a_look_under_churn_is_done_in_a_bounded_number_of_calls() {
    let calls = churned_look(false).expect("the look did not finish under churn");
    assert!(calls <= 300 / STRANGER_BUDGET + 2, "{calls} calls");
}

#[test]
fn negative_control_a_look_that_starts_over_at_a_mapping_never_finishes_under_churn() {
    assert_eq!(
        churned_look(true),
        None,
        "the restart behaviour went unnoticed"
    );
}

#[test]
fn many_more_than_four_looks_under_way_all_complete() {
    let (mut vmos, _jobs, root, ja, _jb) = bare_family(300);
    let job_of = |_: u64| Some(ja);
    let keys: Vec<StrangerKey> = (0..12).map(|i| key_of(vmos.vr(root), ja, i)).collect();
    let mut done = vec![false; keys.len()];
    for _ in 0..1000 {
        // (every look, a thread's of its own, advances a call at a time, round and round)
        for (i, k) in keys.iter().enumerate() {
            vmos.set_logger(1 + i as u64);
            if !done[i] && vmos.strangers_check(k, &job_of) != Strangers::More {
                done[i] = true;
            }
        }
        if done.iter().all(|d| *d) {
            return;
        }
    }
    panic!("looks lost: {done:?}");
}

/// V1: a stranger that maps behind the cursor in the calls between a look's parts is found (the change the check admits comes with the call that
/// answers Clear); one that maps ahead of it is seen by the scan; one of the family's own job is neither.
#[test]
fn a_stranger_that_maps_behind_the_cursor_during_a_look_is_found() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 4000),
        mem: FakeMem::default(),
    };
    let (mut vmos, mut jobs, root, ja, jb) = bare_family(300);
    let job_of = |o: u64| Some(if o >= 700 { jb } else { ja });
    let key = key_of(vmos.vr(root), ja, 3);
    assert_eq!(vmos.strangers_check(&key, &job_of), Strangers::More);
    assert_eq!(vmos.strangers_check(&key, &job_of), Strangers::More);
    let own = mapper(&mut mm, &mut vmos, &mut jobs, (600, ja), (root, 3));
    let stranger = mapper(&mut mm, &mut vmos, &mut jobs, (700, jb), (root, 3));
    let mut r = Strangers::More;
    for _ in 0..100 {
        r = vmos.strangers_check(&key, &job_of);
        if r != Strangers::More {
            break;
        }
    }
    assert_eq!(r, Strangers::Found, "the stranger's mapping was missed");
    std::mem::forget((own, stranger));
}

/// A merge of a stranger's regions behind the cursor: the entry the cursor passed grows over the one it has not reached (`merge_pair` keeps the lower
/// key); the resume looks at the entry before its place again.
#[test]
fn a_merge_behind_the_cursor_that_grows_over_an_unreached_entry_is_found() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 4000),
        mem: FakeMem::default(),
    };
    let mut vmos = Vmos::new();
    let mut jobs = Jobs::new();
    let ja = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let jb = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    vmos.reserve_one().unwrap();
    let v = vmos
        .create_in(&mut jobs, 16, ja, vmos.host_uids(1))
        .unwrap();
    let job_of = |_: u64| Some(jb);
    // (a stranger maps pages 0..2 at BASE and 4..6 two pages beyond a gap: the window is page 5 only)
    let mut a = AddressSpace::new(PageTable::new(&mut mm).unwrap());
    a.set_owner_fresh(5);
    a.set_meter(jb);
    a.reserve_regions(&mut jobs, 3).unwrap();
    a.map_region(&mut vmos, BASE, 2, v, 0, Perms::R).unwrap();
    a.map_region(&mut vmos, BASE + 4 * PAGE, 2, v, 4, Perms::R)
        .unwrap();
    let key = StrangerKey {
        id: v,
        first: 5,
        pages: 1,
        job: ja,
        plain: false,
    };
    let mut cur = StrangerCursor::default();
    // (the first call of a budget of 1 enters the node and passes its first entry, which does not show the window, and stops)
    assert_eq!(
        vmos.strangers_step(&key, &mut cur, 1, &job_of),
        Strangers::More
    );
    // (the gap is mapped and joined: the first entry now covers pages 0..6)
    a.map_region(&mut vmos, BASE + 2 * PAGE, 2, v, 2, Perms::R)
        .unwrap();
    a.merge_near(&mut mm, &mut vmos, &mut jobs, BASE, BASE + 8 * PAGE);
    let mut r = Strangers::More;
    for _ in 0..20 {
        r = vmos.strangers_step(&key, &mut cur, 1, &job_of);
        if r != Strangers::More {
            break;
        }
    }
    assert_eq!(r, Strangers::Found, "the merge hid the stranger's mapping");
    std::mem::forget(a);
}

/// A stranger that mapped behind the cursor and went again leaves nothing behind: the same thread's next call with the same question is Clear (a stale
/// `found` would refuse a fork for a mapping that is not there). A thread killed before it asks again takes its look with it.
#[test]
fn a_stranger_that_mapped_and_went_does_not_refuse_a_later_call_and_a_killed_threads_look_goes() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 4000),
        mem: FakeMem::default(),
    };
    let (mut vmos, mut jobs, root, ja, jb) = bare_family(300);
    let job_of = |o: u64| Some(if o >= 700 { jb } else { ja });
    let key = key_of(vmos.vr(root), ja, 3);
    vmos.set_logger(9);
    assert_eq!(vmos.strangers_check(&key, &job_of), Strangers::More);
    assert_eq!(vmos.strangers_check(&key, &job_of), Strangers::More);
    let mut stranger = mapper(&mut mm, &mut vmos, &mut jobs, (700, jb), (root, 3));
    stranger
        .unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, PAGE)
        .unwrap();
    let mut r = Strangers::More;
    for _ in 0..100 {
        r = vmos.strangers_check(&key, &job_of);
        if r != Strangers::More {
            break;
        }
    }
    assert_eq!(
        r,
        Strangers::Clear,
        "a mapping that is gone refused the call"
    );
    // (a thread killed before it asks again)
    vmos.set_logger(11);
    assert_eq!(vmos.strangers_check(&key, &job_of), Strangers::More);
    vmos.strangers_abandon(11);
    vmos.set_logger(12);
    assert_eq!(vmos.strangers_check(&key, &job_of), Strangers::More);
    vmos.strangers_abandon(12);
    std::mem::forget(stranger);
}

/// Calls until the thread (`set_logger`) gets an answer for `key`.
fn calls_to_finish(
    vmos: &mut Vmos,
    key: &StrangerKey,
    job_of: &dyn Fn(u64) -> Option<JobId>,
) -> (usize, Strangers) {
    for n in 1..1000 {
        let r = vmos.strangers_check(key, job_of);
        if r != Strangers::More {
            return (n, r);
        }
    }
    panic!("no answer");
}

/// A thread's look is its own: another thread's identical question does not take it over; a question of another key replaces it; a killed thread's look is
/// gone (the next question starts at the beginning).
#[test]
fn a_look_belongs_to_its_thread() {
    let (mut vmos, _jobs, root, ja, _jb) = bare_family(300);
    let job_of = |_: u64| Some(ja);
    let key = key_of(vmos.vr(root), ja, 3);
    let (full, _) = {
        vmos.set_logger(1);
        calls_to_finish(&mut vmos, &key, &job_of)
    };
    assert!(full >= 3, "the family needs {full} calls");
    // (thread 1 goes three calls in; thread 2's identical question starts at the beginning)
    vmos.set_logger(1);
    for _ in 0..full - 1 {
        assert_eq!(vmos.strangers_check(&key, &job_of), Strangers::More);
    }
    vmos.set_logger(2);
    assert_eq!(
        vmos.strangers_check(&key, &job_of),
        Strangers::More,
        "thread 2 took over thread 1's look"
    );
    // (thread 1 asks another question: its look is replaced, and the first question starts again)
    vmos.set_logger(1);
    assert_eq!(
        vmos.strangers_check(&key_of(vmos.vr(root), ja, 4), &job_of),
        Strangers::More
    );
    assert_eq!(
        calls_to_finish(&mut vmos, &key, &job_of).0,
        full,
        "the replaced look was kept"
    );
    // (a killed thread's look goes: thread 3 is part-way, is abandoned, and starts again)
    vmos.set_logger(3);
    for _ in 0..full - 1 {
        assert_eq!(vmos.strangers_check(&key, &job_of), Strangers::More);
    }
    vmos.strangers_abandon(3);
    assert_eq!(
        calls_to_finish(&mut vmos, &key, &job_of).0,
        full,
        "an abandoned look was kept"
    );
}

/// Two strangers map behind the cursor, the first goes: the second is still found (a look that noted only the first would clear it with it).
#[test]
fn two_strangers_behind_the_cursor_one_gone_is_still_found() {
    let mut mm = Mm {
        db: FrameDb::new(4000, 4000),
        mem: FakeMem::default(),
    };
    let (mut vmos, mut jobs, root, ja, jb) = bare_family(300);
    let job_of = |o: u64| Some(if o >= 700 { jb } else { ja });
    let key = key_of(vmos.vr(root), ja, 3);
    vmos.set_logger(1);
    assert_eq!(vmos.strangers_check(&key, &job_of), Strangers::More);
    assert_eq!(vmos.strangers_check(&key, &job_of), Strangers::More);
    let mut a = mapper(&mut mm, &mut vmos, &mut jobs, (700, jb), (root, 3));
    let b = mapper(&mut mm, &mut vmos, &mut jobs, (701, jb), (root, 3));
    a.unmap_range(&mut mm, &mut vmos, &mut jobs, BASE, PAGE)
        .unwrap();
    assert_eq!(
        calls_to_finish(&mut vmos, &key, &job_of).1,
        Strangers::Found
    );
    std::mem::forget((a, b));
}
