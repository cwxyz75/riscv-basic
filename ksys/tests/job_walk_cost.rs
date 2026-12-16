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

/// A step of the subtree walks: a budget of jobs, each costing a few lock takes (its own, its parent's to find the next sibling) and slot lookups, whatever the count.
const STEP_BOUND: u64 = JOB_WALK_BUDGET as u64 * 24;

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
    // (the sequence of `kernel/src/user/jobcalls.rs::clamp_and_cap`, repeated here: the kernel's own loop is checked by the census boot, not on the host)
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
            w.jobs.set_sched_own(leaf, sched).unwrap();
            // (the kernel's clamp and mirror, `kernel/src/user/jobcalls.rs::clamp_and_cap`: the job's own, then the walk of the jobs below it)
            w.job_sched.sync_budget(&w.jobs, leaf);
            let mut walk = w.jobs.walk(leaf);
            while w
                .jobs
                .clamp_below_step(&mut walk, sched, JOB_WALK_BUDGET, |j| {
                    w.job_sched.sync_budget(&w.jobs, j)
                })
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
    jobs.set_sched_own(a, sched).unwrap();
    w.job_sched.sync_budget(jobs, a);
    let mut walk = jobs.walk(a);
    // (one job a step: a step that stops with the walk part-way goes on where it was)
    let mut steps = 0;
    while jobs.clamp_below_step(&mut walk, sched, 1, |j| w.job_sched.sync_budget(jobs, j)) {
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

/// KLIM12: harts charge at once, each into its own cells, and every nanosecond is in the jobs above when it is read: more jobs than a hart has cells (so cells are
/// evicted and flushed while the others charge), and the sum of the figures is the total charged. Exact once the charging stops.
#[test]
fn concurrent_charges_from_several_harts_sum_to_the_total() {
    const HARTS: usize = 4;
    let (w, _) = table(FEW);
    let a = w.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let kids: Vec<JobId> = (0..20)
        .map(|_| w.jobs.create(a, Limits::UNLIMITED).unwrap())
        .collect();
    let tags: Vec<u64> = kids.iter().map(|k| w.job_sched.tag(k.index())).collect();
    let table = std::sync::Arc::new(w.job_sched);
    let hs: Vec<_> = (0..HARTS)
        .map(|h| {
            let (table, tags) = (table.clone(), tags.clone());
            std::thread::spawn(move || {
                for i in 0..CHARGES {
                    // (a hart runs jobs in turn: 20 jobs over 8 cells, and one of them charged with an amount that fills a cell)
                    let t = tags[(i as usize * 7 + h) % tags.len()];
                    table.charge_on(h, t, if i % 1000 == 999 { 1 << 29 } else { 3 }, false, 1);
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let per_hart = (CHARGES - CHARGES / 1000) * 3 + (CHARGES / 1000) * (1 << 29);
    let total = HARTS as u64 * per_hart;
    let sum: u64 = kids.iter().map(|k| table.cpu(k.index())).sum();
    assert_eq!(sum, total, "the figures of the jobs are the charged total");
    assert_eq!(table.cpu(a.index()), total);
    assert_eq!(table.cpu(JobId::ROOT.index()), total);
}

/// A charge touches the hart's own cells: no lock, and the same few lookups over 10 and over 10,000 jobs (the climb comes with an eviction, a full cell or the job's end).
#[test]
fn a_charge_costs_the_same_over_ten_jobs_and_ten_thousand() {
    let mut costs = Vec::new();
    for n in [FEW, MANY] {
        let (w, ids) = table(n);
        let tag = w.job_sched.tag(ids[n - 1].index());
        let (c, _) = cost(&w.jobs, || {
            for _ in 0..100 {
                w.job_sched.charge_on(1, tag, 5, false, 1);
            }
        });
        assert_eq!(w.job_sched.cpu(ids[n - 1].index()), 500);
        costs.push((n, c));
    }
    assert_eq!(costs[0].1, costs[1].1, "{costs:?}");
    assert!(
        costs[1].1 <= 100 * 2,
        "{costs:?}: two lookups a charge at most"
    );
}

/// A job that ended has its share handed up its chain, and its slot, used again, starts from nothing: what the harts held for the old job is not the new one's.
#[test]
fn a_slot_used_again_starts_from_nothing_and_the_old_time_stays_above() {
    let (w, _) = table(FEW);
    let jobs = &w.jobs;
    let a = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let c = jobs.create(a, Limits::UNLIMITED).unwrap();
    w.job_sched
        .charge_on(2, w.job_sched.tag(c.index()), 40, false, 1);
    w.job_sched
        .charge_on(3, w.job_sched.tag(c.index()), 2, false, 1);
    let before = w.job_sched.cpu(a.index());
    assert_eq!(before, 42);
    jobs.release(c);
    assert_eq!(jobs.unlink_pending(usize::MAX), 1);
    assert_eq!(
        w.job_sched.cpu(a.index()),
        42,
        "the share went up when the job ended"
    );
    // (the slot comes back for a job somewhere else)
    let d = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    assert_eq!(d.index(), c.index());
    w.job_sched.reset(d.index());
    assert_eq!(w.job_sched.cpu(d.index()), 0);
    w.job_sched
        .charge_on(2, w.job_sched.tag(d.index()), 5, false, 1);
    assert_eq!(
        (w.job_sched.cpu(d.index()), w.job_sched.cpu(a.index())),
        (5, 42)
    );
}

/// KLIM12: the clamp of a `job_set_sched` goes in steps of 256 jobs and ends where the unsliced one does: 10,000 jobs in three levels with limits of their own, the
/// same job lowered both ways, every job's limits equal at the end and no step more than the bound.
#[test]
fn the_clamp_is_sliced_and_ends_as_the_unsliced_one_does() {
    let make = || {
        let (w, ids) = table(MANY);
        for (i, &j) in ids.iter().enumerate() {
            let lim = SchedLimits {
                max_prio: 10 + (i % 50) as u8,
                rt_budget: 100_000 + (i as u64 % 7) * 10_000,
                cpu_weight: 1,
            };
            // (the limit of a job below one is set only when it is under its parent's, as `job_set_sched` checks: the parents' own are the loosest)
            let _ = w.jobs.set_sched_own(j, lim);
        }
        (w, ids)
    };
    let low = SchedLimits {
        max_prio: 30,
        rt_budget: 105_000,
        cpu_weight: 1,
    };
    let (a, _) = make();
    let (b, _) = make();
    a.jobs.set_sched(JobId::ROOT, low).unwrap();
    // (the same, in steps)
    b.jobs.set_sched_own(JobId::ROOT, low).unwrap();
    let mut walk = b.jobs.walk(JobId::ROOT);
    let (mut steps, mut worst) = (0, 0u64);
    loop {
        let m = mark(&b.jobs);
        let more = b
            .jobs
            .clamp_below_step(&mut walk, low, JOB_WALK_BUDGET, |j| {
                b.job_sched.sync_budget(&b.jobs, j)
            });
        worst = worst.max(since(&b.jobs, &m));
        steps += 1;
        if !more {
            break;
        }
    }
    assert!(steps >= MANY / JOB_WALK_BUDGET, "{steps} steps");
    assert!(
        worst <= STEP_BOUND,
        "a step of {JOB_WALK_BUDGET} jobs cost {worst}, bound {STEP_BOUND}"
    );
    let mut lowered = 0;
    for i in 0..a.jobs.slots() as u32 {
        let id = JobId::from_index(i);
        assert_eq!(a.jobs.sched(id), b.jobs.sched(id), "job {i}");
        lowered += usize::from(b.jobs.sched(id).is_some_and(|s| s.max_prio == 30));
    }
    assert!(
        lowered > MANY / 10,
        "{lowered} jobs were above the new limit"
    );
    eprintln!("clamp: {steps} steps, worst {worst}");
}

/// T375: `job_set_sched`'s cap of the threads looks at the threads of the subtree and no other: a job of one process of one thread is lowered while 10 and then 10,000
/// unrelated threads (of a process of another job) exist, and the count of threads looked at is 1 both times (the shard loop over the thread table looked at them all).
#[test]
fn the_cap_of_job_set_sched_looks_at_the_threads_of_the_subtree_only() {
    let low = SchedLimits {
        max_prio: 20,
        rt_budget: 0,
        cpu_weight: 1,
    };
    let mut seen = Vec::new();
    for others in [FEW as u64, MANY as u64] {
        let mut pw = common::procs::world(200);
        let (mine, other) = (
            pw.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap(),
            pw.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap(),
        );
        for (pid, job, tids) in [(10u64, mine, 1u64), (11, other, others)] {
            let p = common::procs::blank(&mut pw.mm, &pw.kernel, job);
            for t in 0..tids {
                p.lock().live_tids.try_insert(1000 * pid + t).unwrap();
            }
            ksys::put_process(&pw.us.shared.procs, pid, p);
            pw.jobs.reserve_member(job).unwrap();
            pw.jobs.add_member(job, pid);
        }
        pw.jobs.set_sched_own(mine, low).unwrap();
        let mut looked = Vec::new();
        ksys::job_cap_threads(
            &pw.us.shared.procs,
            &mut pw.jobs,
            mine,
            low,
            JOB_WALK_BUDGET,
            |t, max| {
                looked.push((t, max));
            },
        );
        assert_eq!(looked, vec![(10_000, 20)], "{others} unrelated threads");
        seen.push(looked.len());
    }
    assert_eq!(seen[0], seen[1]);
}

/// T375: the walk clamps a job before it gives that job's processes (a process's threads are never held to a figure its job does not have yet), and a process's threads
/// come 16 at a time: 40 threads read as 16, 16 and 8, none twice, none missed, in a job below the target whose limit was above the new one.
#[test]
fn the_cap_clamps_a_job_first_and_reads_threads_in_batches_of_16() {
    let low = SchedLimits {
        max_prio: 20,
        rt_budget: 0,
        cpu_weight: 1,
    };
    let mut pw = common::procs::world(200);
    let top = pw.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let below = pw.jobs.create(top, Limits::UNLIMITED).unwrap();
    let p = common::procs::blank(&mut pw.mm, &pw.kernel, below);
    for t in 1..=40 {
        p.lock().live_tids.try_insert(t).unwrap();
    }
    ksys::put_process(&pw.us.shared.procs, 12, p);
    pw.jobs.reserve_member(below).unwrap();
    pw.jobs.add_member(below, 12);
    assert!(pw.jobs.sched(below).unwrap().max_prio > 20);
    pw.jobs.set_sched_own(top, low).unwrap();
    let mut got = Vec::new();
    ksys::job_cap_threads(
        &pw.us.shared.procs,
        &mut pw.jobs,
        top,
        low,
        JOB_WALK_BUDGET,
        |t, max| {
            got.push((t, max));
        },
    );
    assert_eq!(got, (1..=40).map(|t| (t, 20)).collect::<Vec<_>>());
    assert_eq!(pw.jobs.sched(below).unwrap().max_prio, 20);
    let p = pw.us.shared.procs.get(&12).unwrap();
    let sizes: Vec<usize> = [0u64, 16, 32]
        .iter()
        .map(|&after| ksys::live_batch(p, after).1)
        .collect();
    assert_eq!(sizes, vec![16, 16, 8]);
}

/// T375: stepped by one or two jobs at a time (`More` between steps), the walk gives the same threads, each at its own job's maximum, as the walk in one step:
/// a tree with siblings, jobs with no process, a process above a child job and a thread-less process; each job is clamped before its processes are given.
#[test]
fn the_cap_walk_is_the_same_in_steps_of_one_and_two_jobs() {
    let low = SchedLimits {
        max_prio: 20,
        rt_budget: 0,
        cpu_weight: 1,
    };
    let mut results = Vec::new();
    for budget in [1usize, 2, usize::MAX] {
        let mut pw = common::procs::world(200);
        let top = pw.jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let a = pw.jobs.create(top, Limits::UNLIMITED).unwrap();
        let empty = pw.jobs.create(top, Limits::UNLIMITED).unwrap();
        let a1 = pw.jobs.create(a, Limits::UNLIMITED).unwrap();
        let b = pw.jobs.create(top, Limits::UNLIMITED).unwrap();
        // (a lower maximum of its own in `b`: the cap uses each job's own)
        pw.jobs
            .set_sched_own(
                b,
                SchedLimits {
                    max_prio: 15,
                    ..low
                },
            )
            .unwrap();
        let _ = empty;
        for (pid, job, tids) in [
            (20u64, top, 3u64),
            (21, a, 17),
            (22, a1, 1),
            (23, b, 2),
            (24, b, 0),
        ] {
            let p = common::procs::blank(&mut pw.mm, &pw.kernel, job);
            for t in 0..tids {
                p.lock().live_tids.try_insert(100 * pid + t).unwrap();
            }
            ksys::put_process(&pw.us.shared.procs, pid, p);
            pw.jobs.reserve_member(job).unwrap();
            pw.jobs.add_member(job, pid);
        }
        pw.jobs.set_sched_own(top, low).unwrap();
        let mut got = Vec::new();
        ksys::job_cap_threads(
            &pw.us.shared.procs,
            &mut pw.jobs,
            top,
            low,
            budget,
            |t, m| got.push((t, m)),
        );
        got.sort();
        results.push(got);
    }
    assert_eq!(results[0].len(), 3 + 17 + 1 + 2);
    assert_eq!(results[0], results[1]);
    assert_eq!(results[0], results[2]);
    assert!(results[0]
        .iter()
        .all(|&(t, m)| m == 20 || (t / 100 == 23 && m == 15)));
}
