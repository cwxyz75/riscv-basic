//! KLIM11: the index of the jobs whose list of memory-pressure objects (or of pagers) is not empty (`JobHeads::note_listed`, `note_unlisted`, `seek_listed`), under
//! loom. Run with
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test job_listed_index
//! (`make os-models-ledger` runs it and its negative controls). Without the cfg this file is empty.
//!
//! A job's list is changed under the job's lock, and in the take that makes it not empty the head's byte is set and then the chunk's summary bit (a read-modify-
//! write that releases the byte); in the take that empties it the byte is cleared. A walk reads the summary with no lock, then the chunk's bytes, then takes
//! each listed job's lock. A walk that finds a chunk whose bytes are all clear clears its summary bit and looks again (a job listed in between sets the bit
//! after the clear, or the look after the clear sees its byte). Models: a job listing while a walk runs and another job listing and unlisting its one entry in
//! the same chunk (a stale bit for the walk to settle). Every interleaving ends with the entry listed under the first job found by a pass that runs
//! after everything (**none is lost**: the bit is not left clear over a listed job), the walk that began after the listing returned having found it, and
//! the pass taking the lock of that job and no other (**none is retained**: a job whose list emptied is not visited). Negative controls:
//! `fault-listed-relaxed` (the bit is set by a relaxed read-modify-write: a walk that sees it need not see the byte, finds the chunk empty and clears
//! the bit over a listed job), `fault-listed-no-rescan` (the clear is not followed by a look: a job listed meanwhile is hidden) and `fault-listed-stays`
//! (the byte is left set when the list empties: the walk takes the lock of a job with nothing).
#![cfg(loom)]

use kcore::job::{JobId, Jobs, Limits, PressureCursor};
use kcore::object::ObjId;
use loom::sync::atomic::{AtomicBool, Ordering};
use loom::sync::Arc;
use loom::thread;

fn obj(i: u64) -> ObjId {
    ObjId::from_words([i, 0]).unwrap()
}

/// A whole pass of the walk of `pagers` or of pressure objects.
fn pass(jobs: &Jobs, pagers: bool) -> Vec<ObjId> {
    let mut cursor = PressureCursor::start();
    let mut all = Vec::new();
    let mut out = [obj(0); 4];
    while !cursor.ended() {
        let n = if pagers {
            jobs.pager_next(&mut cursor, &mut out)
        } else {
            jobs.pressure_next(&mut cursor, &mut out)
        };
        all.extend_from_slice(&out[..n]);
    }
    all
}

fn takes(jobs: &Jobs) -> u64 {
    (0..jobs.slots() as u32)
        .map(|i| jobs.lock_takes(JobId::from_index(i)))
        .sum()
}

fn builder() -> loom::model::Builder {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b
}

fn model(pagers: bool) {
    builder().check(move || {
        let jobs = Jobs::new();
        let a = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let b = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        // (a stale bit: b listed and unlisted before the threads start, so the chunk's bit is set over bytes that are all clear)
        add(&jobs, b, 9, pagers);
        remove(&jobs, b, 9, pagers);
        let jobs = Arc::new(jobs);
        let done = Arc::new(AtomicBool::new(false));
        let adder = {
            let (jobs, done) = (jobs.clone(), done.clone());
            thread::spawn(move || {
                add(&jobs, a, 1, pagers);
                done.store(true, Ordering::Release);
            })
        };
        let churn = {
            let jobs = jobs.clone();
            thread::spawn(move || {
                add(&jobs, b, 2, pagers);
                remove(&jobs, b, 2, pagers);
            })
        };
        let walker = {
            let (jobs, done) = (jobs.clone(), done.clone());
            thread::spawn(move || {
                let listed_before = done.load(Ordering::Acquire);
                let found = pass(&jobs, pagers);
                if listed_before {
                    assert!(
                        found.contains(&obj(1)),
                        "the walk missed an entry listed before it began"
                    );
                }
            })
        };
        adder.join().unwrap();
        churn.join().unwrap();
        walker.join().unwrap();
        // (quiescence: the entry of job `a` is found, by a pass that takes that job's lock and no other)
        let before = takes(&jobs);
        let found = pass(&jobs, pagers);
        assert_eq!(found, vec![obj(1)], "the entry of job a was lost");
        assert_eq!(
            takes(&jobs) - before,
            1,
            "a job with nothing listed was visited"
        );
    });
}

fn add(jobs: &Jobs, j: JobId, i: u64, pagers: bool) {
    if pagers {
        jobs.pager_reserve_add(j, obj(i)).unwrap();
    } else {
        jobs.pressure_add(j, obj(i)).unwrap();
    }
}

fn remove(jobs: &Jobs, j: JobId, i: u64, pagers: bool) {
    if pagers {
        jobs.pager_remove(j, obj(i));
    } else {
        jobs.pressure_remove(j, obj(i));
    }
}

#[test]
fn a_listing_beside_a_walk_and_a_stale_bit_loses_nothing_and_retains_nothing() {
    model(false);
}

#[test]
fn the_pagers_index_is_the_same() {
    model(true);
}
