//! KLIM12 (OD406, OD407, KW1): no call, fault path or worker costs time in proportion to the number of jobs. Each walk the inventory (KW1 in SYSCALLS.md) lists is
//! run over a table of 10 jobs and over one of 10,000, and what it costs, in slots looked at (`JobHeads::slot_looks`) and job locks taken (`Jobs::lock_takes`),
//! is held to a bound that does not depend on the count: the same figure for both.
use abi::rights::Rights;
use kcore::job::{JobId, Jobs, Limits, PressureCursor, SchedLimits, JOB_WALK_BUDGET};
use kcore::object::ObjId;

mod common;
use common::*;

const FEW: usize = 10;
const CHARGES: u64 = if cfg!(miri) { 200 } else { 10_000 };
/// (under Miri the table is smaller: the shape, a table of several chunks, is the same)
const MANY: usize = if cfg!(miri) { 700 } else { 10_000 };

/// A reading of the counters: job locks taken, then slots looked at. (Counting the takes looks at every slot, which the host's directory counts, so a reading
/// takes the looks right after the takes and `since` takes them before: the readings' own lookups stay outside what is measured.)
struct Mark {
    takes: u64,
    looks: u64,
}

fn takes(jobs: &Jobs) -> u64 {
    (0..jobs.slots() as u32)
        .map(|i| jobs.lock_takes(JobId::from_index(i)))
        .sum()
}

fn mark(jobs: &Jobs) -> Mark {
    let takes = takes(jobs);
    Mark {
        takes,
        looks: jobs.heads().slot_looks(),
    }
}

/// Slots looked at (the walks' counts and every lookup of a slot the host's directory makes) and locks taken since `m`.
fn since(jobs: &Jobs, m: &Mark) -> u64 {
    let looks = jobs.heads().slot_looks();
    (looks - m.looks) + (takes(jobs) - m.takes)
}

/// What `f` costs.
fn cost<R>(jobs: &Jobs, f: impl FnOnce() -> R) -> (u64, R) {
    let before = mark(jobs);
    let r = f();
    (since(jobs, &before), r)
}

/// A world with `n` jobs below the root (a tenth of them one level down: the tree is not flat), a handle to the root and one to the last.
fn table(n: usize) -> (World, Vec<JobId>) {
    let w = world();
    let mut ids = Vec::new();
    for i in 0..n {
        let parent = if i >= 10 && i % 10 == 0 {
            ids[i / 10]
        } else {
            JobId::ROOT
        };
        ids.push(w.jobs.create(parent, Limits::UNLIMITED).unwrap());
    }
    (w, ids)
}

fn handle(w: &mut World, id: JobId) -> u64 {
    job_handle_in(
        &mut w.objs.cx(),
        &mut w.handles,
        &mut w.jobs,
        id,
        Rights::JOB,
    )
}

/// The most a call of the inventory may cost, whatever the count: a few reads of the ledger, a step's worth of looks at most.
const BOUND: u64 = JOB_WALK_BUDGET as u64;

#[test]
fn the_job_topic_costs_the_same_over_ten_jobs_and_ten_thousand() {
    let mut costs = Vec::new();
    for n in [FEW, MANY] {
        let (mut w, ids) = table(n);
        let (root, leaf) = (handle(&mut w, JobId::ROOT), handle(&mut w, ids[n - 1]));
        // (some CPU time in the last job and the first: the root's reading is the sum)
        for (j, ns) in [(ids[0], 5_000u64), (ids[n - 1], 7_000)] {
            w.job_sched.charge(w.job_sched.tag(j.index()), ns, false, 1);
        }
        let before = mark(&w.jobs);
        let r = w.job_record(root).unwrap();
        let c_root = since(&w.jobs, &before);
        assert_eq!(r.cpu_ns, 12_000, "the whole table's time, {n} jobs");
        let before = mark(&w.jobs);
        let r = w.job_record(leaf).unwrap();
        let c_leaf = since(&w.jobs, &before);
        assert_eq!(r.cpu_ns, 7_000);
        costs.push((n, c_root, c_leaf));
    }
    for &(n, c_root, c_leaf) in &costs {
        assert!(
            c_root <= BOUND && c_leaf <= BOUND,
            "the JOB topic over {n} jobs: root {c_root}, leaf {c_leaf}"
        );
    }
    assert_eq!(
        (costs[0].1, costs[0].2),
        (costs[1].1, costs[1].2),
        "{costs:?}: the same cost over {FEW} and {MANY} jobs"
    );
}

#[test]
fn job_set_sched_syncs_the_jobs_below_and_no_others() {
    // (the sequence of `kernel/src/user/jobcalls.rs::sync_budgets`, repeated here: the kernel's own loop is checked by the census boot, not on the host)
    let sched = SchedLimits {
        max_prio: 30,
        rt_budget: 1_000_000,
        cpu_weight: 5,
    };
    let mut costs = Vec::new();
    for n in [FEW, MANY] {
        let (w, ids) = table(n);
        let leaf = ids[n - 1];
        let (c, _) = cost(&w.jobs, || {
            w.jobs.set_sched(leaf, sched).unwrap();
            // (the kernel's mirror of the budgets, `kernel/src/user/jobcalls.rs`: the job's own, then the walk of the jobs below it)
            w.job_sched.sync_budget(&w.jobs, leaf);
            let mut walk = w.jobs.walk(leaf);
            while w
                .job_sched
                .sync_below_step(&w.jobs, &mut walk, JOB_WALK_BUDGET)
            {}
        });
        costs.push((n, c));
    }
    assert!(
        costs.iter().all(|&(_, c)| c <= BOUND),
        "job_set_sched of a leaf: {costs:?}"
    );
}

/// The mirror reaches every job below the target and no job beside it.
#[test]
fn the_budget_mirror_reaches_the_subtree() {
    let (w, _) = table(FEW);
    let jobs = &w.jobs;
    let a = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let b = jobs.create(a, Limits::UNLIMITED).unwrap();
    let c = jobs.create(a, Limits::UNLIMITED).unwrap();
    let d = jobs.create(c, Limits::UNLIMITED).unwrap();
    let beside = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let sched = SchedLimits {
        max_prio: 30,
        rt_budget: 1_000_000,
        cpu_weight: 5,
    };
    jobs.set_sched(a, sched).unwrap();
    w.job_sched.sync_budget(jobs, a);
    let mut walk = jobs.walk(a);
    // (one job a step: a step that stops with the walk part-way goes on where it was)
    let mut steps = 0;
    while w.job_sched.sync_below_step(jobs, &mut walk, 1) {
        steps += 1;
    }
    assert!(steps >= 3, "{steps} steps for three jobs below");
    let left = |j: JobId| w.job_sched.rt_left(w.job_sched.tag(j.index()), 0).unwrap();
    assert_eq!([left(a), left(b), left(c), left(d)], [1_000_000; 4]);
    assert_eq!(
        left(beside),
        kcore::sched2::RT_WINDOW,
        "a job beside is not looked at"
    );
}

/// KLIM12: a charge counts in the job and in every job above it, so a subtree's time is one load; the time of a job that ended stays in the jobs above.
#[test]
fn a_charge_counts_in_every_job_above_and_stays_when_the_job_ends() {
    let (w, _) = table(FEW);
    let jobs = &w.jobs;
    let a = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let b = jobs.create(a, Limits::UNLIMITED).unwrap();
    let c = jobs.create(b, Limits::UNLIMITED).unwrap();
    let side = jobs.create(a, Limits::UNLIMITED).unwrap();
    let cpu = |j: JobId| w.job_sched.cpu(j.index());
    w.job_sched
        .charge(w.job_sched.tag(c.index()), 100, false, 1);
    w.job_sched
        .charge(w.job_sched.tag(side.index()), 7, false, 1);
    w.job_sched.charge(w.job_sched.tag(b.index()), 20, true, 1);
    assert_eq!(
        [cpu(c), cpu(b), cpu(side), cpu(a), cpu(JobId::ROOT)],
        [100, 120, 7, 127, 127]
    );
    // (the job ends and its slot goes back: the time it ran stays above it, the slot starts from nothing)
    let old = w.job_sched.tag(c.index());
    jobs.release(c);
    assert_eq!(jobs.unlink_pending(usize::MAX), 1);
    w.job_sched.reset(c.index());
    assert_eq!([cpu(c), cpu(b), cpu(a)], [0, 120, 127]);
    w.job_sched.charge(old, 50, false, 2); // a late charge of the old job: dropped everywhere
    assert_eq!([cpu(c), cpu(b), cpu(a)], [0, 120, 127]);
}

/// The sliced walks over the index of listed jobs and over the heads, one step: no more than a budget of looks, whatever the number of jobs; a pass over
/// 10,000 jobs of which 3 list an object follows the index (`published / 4096` words, the chunks that hold one).
#[test]
fn the_walks_of_workers_cost_a_step_or_the_jobs_they_find() {
    let mut passes = Vec::new();
    let mut steps = Vec::new();
    for n in [FEW, MANY] {
        let (w, ids) = table(n);
        for (i, j) in [ids[0], ids[n / 2], ids[n - 1]].into_iter().enumerate() {
            w.jobs
                .pressure_add(j, ObjId::from_words([i as u64, 0]).unwrap())
                .unwrap();
        }
        // (a pass of the pressure walk, as the memory worker makes it)
        let (mut cursor, mut found) = (PressureCursor::start(), 0);
        let mut out = [ObjId::from_words([0, 0]).unwrap(); 8];
        let (mut worst, mut total) = (0u64, 0u64);
        while !cursor.ended() {
            let step = mark(&w.jobs);
            found += w.jobs.pressure_next(&mut cursor, &mut out);
            let c = since(&w.jobs, &step);
            worst = worst.max(c);
            total += c;
        }
        assert_eq!(found, 3);
        passes.push((n, total));
        steps.push((n, worst));
        // (a step of the collector's roots: a budget of heads, as it was)
        let before = w.jobs.heads().slot_looks();
        let mut at = 0u32;
        w.jobs
            .heads()
            .held_objects_step(&mut at, JOB_WALK_BUDGET, |_| {});
        // (the step's own count of heads, and the lookups of their slots the host's directory counts: a look is two reads of a head)
        let looked = w.jobs.heads().slot_looks() - before;
        let heads = w.jobs.slots().min(JOB_WALK_BUDGET) as u64;
        assert!(
            (heads..=2 * heads).contains(&looked),
            "{looked} looks for {heads} heads"
        );
        // (the reap of closed exception channels with no close: the stack is empty, no job is looked at, none locked)
        let (c, _) = cost(&w.jobs, || {
            let mut cursor = 0u32;
            assert!(w.jobs.heads().next_closed(&mut cursor).is_none());
        });
        assert_eq!(c, 0, "the reap with no closed channel, {n} jobs");
    }
    assert!(steps.iter().all(|&(_, c)| c <= BOUND), "a step: {steps:?}");
    // (the pass over the index: the table's own size over 4,096 and the three jobs found, never the 10,000)
    assert!(passes[1].1 <= BOUND, "a pass over {MANY} jobs: {passes:?}");
}

/// The walk of a `job_kill` follows the subtree of the job killed: a leaf among 10,000 jobs takes its own lock, the cost of a leaf in 10.
#[test]
fn a_kill_walk_costs_the_subtree_it_kills() {
    let mut costs = Vec::new();
    for n in [FEW, MANY] {
        let (w, ids) = table(n);
        let leaf = ids[n - 1];
        let (c, _) = cost(&w.jobs, || {
            let mut walk = w.jobs.walk(leaf);
            while w.jobs.walk_next(&mut walk).is_some() {}
        });
        costs.push((n, c));
    }
    assert_eq!(costs[0].1, costs[1].1, "{costs:?}");
    assert!(costs[1].1 <= BOUND);
}

/// The control of this file: the whole-table forms, which no call makes, do cost the table, so the counters see a walk when there is one.
#[test]
fn the_whole_table_forms_say_so_and_cost_the_table() {
    let (w, _) = table(MANY);
    let before = w.jobs.heads().slot_looks();
    let mut seen = 0;
    w.jobs.for_each_live_whole_table(|_| seen += 1);
    assert_eq!(seen, MANY + 1);
    assert!(w.jobs.heads().slot_looks() - before >= MANY as u64);
    let before = w.jobs.heads().slot_looks();
    let _ = w.jobs.heads().held_objects_whole_table().count();
    assert!(w.jobs.heads().slot_looks() - before >= MANY as u64);
}

/// KLIM12: harts charge the jobs of one subtree at once, and the root's total loses none of it (the adds are atomic, no ordering pair is involved).
#[test]
fn concurrent_charges_add_up_in_the_job_above() {
    let (w, ids) = table(FEW);
    let a = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let kids: Vec<JobId> = (0..4)
        .map(|_| w.jobs.create(a, Limits::UNLIMITED).unwrap())
        .collect();
    let tags: Vec<u64> = kids.iter().map(|k| w.job_sched.tag(k.index())).collect();
    let table = std::sync::Arc::new(w.job_sched);
    let _ = ids;
    let hs: Vec<_> = tags
        .into_iter()
        .map(|t| {
            let table = table.clone();
            std::thread::spawn(move || {
                for _ in 0..CHARGES {
                    table.charge(t, 3, false, 1);
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    assert_eq!(table.cpu(a.index()), 4 * CHARGES * 3);
    assert_eq!(table.cpu(JobId::ROOT.index()), 4 * CHARGES * 3);
}
