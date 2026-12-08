//! LGS3 (OD342, the Fable review): a subtree walk (`Jobs::walk`, `walk_next`: `job_kill`'s victims, the job channel's `cover`) against the free of a
//! child job it is about to step onto and the reuse of that slot as another job's child. Run with
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test job_walk_concurrency
//! (`make os-models-ledger` runs it, and the negative control `fault-job-walk-no-recheck`). Without the cfg this file is empty.
//!
//! The model: jobs P and Q below the root, and C below P whose one use a second thread holds. That thread releases C (its last use: the record is
//! freed with no lock, its bit in P's child set cleared), makes a new child N of Q (the lowest free slot: C's), and gives N process 99. The first
//! thread walks P's subtree. A child set is read under the parent's lock but the child's free takes no lock, so the walk can read C's bit, lose the
//! race to the free and the reuse, and then take a use of N: checked, the walk never yields process 99 (a job outside P's subtree) and leaves every
//! use as it found it.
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
    assert!(
        !seen.contains(&OUTSIDE),
        "the walk of P yielded a process of {n:?}, a child of Q made in a freed child's slot"
    );
    // every use is as it was: N goes with its creator's use, and P and Q with theirs
    jobs.remove_member(n, OUTSIDE);
    jobs.release(n);
    assert!(
        !jobs.exists(n),
        "N is freed with its one use: the walk left none on it"
    );
    jobs.release(p);
    jobs.release(q);
    assert!(
        !jobs.exists(p) && !jobs.exists(q),
        "P and Q are freed with their one use each"
    );
}

#[test]
fn a_walk_never_steps_onto_a_freed_childs_slot() {
    shuttle::check_random(model, 2000);
    shuttle::check_pct(model, 2000, 3);
}
