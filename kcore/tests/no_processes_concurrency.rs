//! LGS3 (OD342): a job object's NO_PROCESSES kept with no ledger lock (`JobHeads::sync_np`, a level of `ipc::sync_job_signals`) under loom. Run with
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test no_processes_concurrency
//! (`make os-models-np` runs it and its negative control). Without the cfg this file is empty.
//!
//! The process count is an atomic (the ledger's counter, `SeqCst`, never stocked) and the job object's flag is a bool under a mutex (its `OBJ`).
//! Thread A makes a process in the job (the count up, then a sync); thread B makes one and ends it (up, sync, down, sync). Every interleaving ends
//! with the flag showing whether the count is 0, and the head's `np_shown` saying the same. The interleaving that needs the re-read: B's second sync
//! reads 0 under the lock and is about to store the head; A's increment lands and A's sync sees the head still showing "processes" and skips; B
//! stores "no processes". Negative control: `fault-np-no-reread` (no read of the count after the set) must fail it.
#![cfg(loom)]

use kcore::job::JobId;
use kcore::jobhead::JobHeads;
use loom::sync::atomic::{AtomicU64, Ordering};
use loom::sync::{Arc, Mutex};
use loom::thread;

struct World {
    heads: JobHeads,
    count: AtomicU64,
    flag: Mutex<bool>,
}

fn sync(w: &World) {
    let job = JobId::ROOT;
    let count = || w.count.load(Ordering::SeqCst);
    w.heads.sync_np(job, &count, &mut |set| {
        let mut g = w.flag.lock().unwrap();
        *g = set();
        true
    });
}

#[test]
fn no_processes_follows_the_count() {
    loom::model(|| {
        let w = Arc::new(World {
            heads: JobHeads::with_slots(1),
            count: AtomicU64::new(0),
            flag: Mutex::new(true),
        });
        let a = {
            let w = w.clone();
            thread::spawn(move || {
                w.count.fetch_add(1, Ordering::SeqCst);
                sync(&w);
            })
        };
        let b = {
            let w = w.clone();
            thread::spawn(move || {
                w.count.fetch_add(1, Ordering::SeqCst);
                sync(&w);
                w.count.fetch_sub(1, Ordering::SeqCst);
                sync(&w);
            })
        };
        a.join().unwrap();
        b.join().unwrap();
        let count = w.count.load(Ordering::SeqCst);
        let flag = *w.flag.lock().unwrap();
        assert_eq!(count, 1);
        assert_eq!(flag, count == 0, "NO_PROCESSES shows the count");
        assert_eq!(
            w.heads.np_shown(JobId::ROOT),
            flag,
            "the head says what the object shows"
        );
    });
}
