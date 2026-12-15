//! LGS3 (OD342, the Fable review): a subtree walk (`Jobs::walk`, `walk_next`: `job_kill`'s victims, the job channel's `cover`) against the free of a
//! child job it is about to step onto and the reuse of that slot as another job's child. Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test job_walk_concurrency
//! (`make os-models-ledger` runs it, and the negative control `fault-job-unlink-early`). Without the cfg this file is empty.
//!
//! The model: jobs P and Q below the root, and C below P whose one use a second thread holds. That thread releases C (its last use: the record is
//! freed with no lock), runs the collector's unlink (`unlink_pending`: C leaves P's child list under P's lock, and only then is its slot given back),
//! makes a new child N of Q (the lowest free slot: C's), and gives N process 99. The first thread walks P's subtree, which reads P's child list under
//! P's lock. The slot is not reused until it is out of that list (KLIM1), so the walk never reads C's index and meets N: checked, the walk never yields
//! process 99 (a job outside P's subtree) and leaves every use as it found it. With `fault-job-unlink-early` the free gives the slot back at once, and
//! the walk can read C's index, lose the race to the reuse, and take a use of N.
#![cfg(shuttle)]

use kcore::job::{JobId, Jobs, Limits};
use shuttle::thread;

/// The process the job outside the walked subtree is given.
const OUTSIDE: u64 = 99;

fn model() {
    let jobs = Jobs::new();
    let p = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let q = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let c = jobs.create(p, Limits::UNLIMITED).unwrap();
    let other = jobs.clone();
    // the collector: takes the dead job out of its parent's list and gives its slot back, whenever it runs
    let sweeper = jobs.clone();
    let collector = thread::spawn(move || {
        sweeper.unlink_pending(usize::MAX);
    });
    let freer = thread::spawn(move || {
        other.release(c);
        let n = other.create(q, Limits::UNLIMITED).unwrap();
        other.reserve_member(n).unwrap();
        other.add_member(n, OUTSIDE);
        n
    });
    let mut w = jobs.walk(p);
    let mut seen = Vec::new();
    for _ in 0..16 {
        match jobs.walk_next(&mut w) {
            Some(pid) => seen.push(pid),
            None => break,
        }
    }
    assert!(w.ended(), "the walk ended");
    let n = freer.join().unwrap();
    collector.join().unwrap();
    jobs.unlink_pending(usize::MAX);
    assert!(
        !seen.contains(&OUTSIDE),
        "the walk of P yielded a process of {n:?}, a child of Q made in a freed child's slot"
    );
    // every use is as it was: N goes with its creator's use, and P and Q with theirs
    jobs.remove_member(n, OUTSIDE);
    jobs.release(n);
    jobs.unlink_pending(usize::MAX);
    assert!(
        !jobs.exists(n),
        "N is freed with its one use: the walk left none on it"
    );
    jobs.release(p);
    jobs.release(q);
    jobs.unlink_pending(usize::MAX);
    assert!(
        !jobs.exists(p) && !jobs.exists(q),
        "P and Q are freed with their one use each"
    );
}

/// T346 (OD160): seeds of shuttle's PCT scheduler (depth 3, 100 iterations each) that show `fault-job-unlink-early`, run before the searches so that the
/// fault's negative control is caught on every run, not on most (the random scheduler never reaches it; the PCT search alone missed it once in a CI run of
/// the obj0-registry epic's smoke, run 48481987450). Found by running the control with seeds 1, 2, 3, ... and keeping the first that fail. Without the fault
/// they are a few more schedules of the search. A seed names a schedule of this model over this code: when a change moves the schedules and the control is
/// no longer caught (`scripts/neg_control.sh` says so), search again.
const KNOWN_PCT_SEEDS: &[u64] = &[15, 21, 26];

fn pct_seed(seed: u64) {
    use shuttle::scheduler::PctScheduler;
    use shuttle::{Config, Runner};
    Runner::new(PctScheduler::new_from_seed(seed, 3, 100), Config::default()).run(model);
}

#[test]
fn a_walk_never_steps_onto_a_freed_childs_slot() {
    for &seed in KNOWN_PCT_SEEDS {
        pct_seed(seed);
    }
    shuttle::check_random(model, 2000);
    shuttle::check_pct(model, 2000, 3);
}
