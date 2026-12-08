//! LGS3 (OD342): a job object's NO_PROCESSES kept with no ledger lock (`JobHeads::sync_np`, a level of `ipc::sync_job_signals`) under loom. Run with
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test no_processes_concurrency
//! (`make os-models-ledger` runs it and its negative control). Without the cfg this file is empty.
//!
//! A job and its parent. Each has a process count (the ledger's counter, `SeqCst`, never stocked: a process in the job counts in the job and in the
//! parent, as the ledger's chain charge makes it) and an object whose flag is a bool under a mutex (its `OBJ`); `ipc::sync_job_signals` syncs the
//! job's level, then the parent's. Thread A makes a process in the job (both counts up, then a sync from the job); thread B makes one in the parent
//! and ends it (the parent's count up, a sync from the parent, down, a sync). Every interleaving ends with each flag showing whether its count is 0,
//! and each head's `np_shown` saying the same. The interleaving that needs the re-read: B's second sync reads 0 under the parent's lock and is about
//! to store the head; A's increment of the parent lands and A's sync of the parent's level sees the head still showing "processes" and skips; B
//! stores "no processes". Negative control: `fault-np-no-reread` (no read of the count after the set) must fail it.
#![cfg(loom)]

use kcore::job::JobId;
use kcore::jobhead::JobHeads;
use loom::sync::atomic::{AtomicU64, Ordering};
use loom::sync::{Arc, Mutex};
use loom::thread;

/// The job (index 1) and its parent (index 0).
const JOB: usize = 1;
const PARENT: usize = 0;

struct World {
    heads: JobHeads,
    count: [AtomicU64; 2],
    flag: [Mutex<bool>; 2],
}

/// `ipc::sync_job_signals` from level `from` up: each level's head against its own count and object.
fn sync(w: &World, from: usize) {
    for level in (0..=from).rev() {
        let count = || w.count[level].load(Ordering::SeqCst);
        w.heads
            .sync_np(JobId::from_index(level as u32), &count, &mut |set| {
                let mut g = w.flag[level].lock().unwrap();
                *g = set();
                true
            });
    }
}

#[test]
fn no_processes_follows_the_count() {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(|| {
        let w = Arc::new(World {
            heads: JobHeads::with_slots(2),
            count: [AtomicU64::new(0), AtomicU64::new(0)],
            flag: [Mutex::new(true), Mutex::new(true)],
        });
        let a = {
            let w = w.clone();
            thread::spawn(move || {
                // (the chain charge: the job, then its parent)
                w.count[JOB].fetch_add(1, Ordering::SeqCst);
                w.count[PARENT].fetch_add(1, Ordering::SeqCst);
                sync(&w, JOB);
            })
        };
        let b = {
            let w = w.clone();
            thread::spawn(move || {
                w.count[PARENT].fetch_add(1, Ordering::SeqCst);
                sync(&w, PARENT);
                w.count[PARENT].fetch_sub(1, Ordering::SeqCst);
                sync(&w, PARENT);
            })
        };
        a.join().unwrap();
        b.join().unwrap();
        for level in [JOB, PARENT] {
            let count = w.count[level].load(Ordering::SeqCst);
            let flag = *w.flag[level].lock().unwrap();
            assert_eq!(count, 1);
            assert_eq!(flag, count == 0, "NO_PROCESSES shows the count");
            assert_eq!(
                w.heads.np_shown(JobId::from_index(level as u32)),
                flag,
                "the head says what the object shows"
            );
        }
    });
}
