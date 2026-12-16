//! KLIM11: the index of the jobs whose list of memory-pressure objects (or of pagers) is not empty (`JobHeads::note_listed`, `note_unlisted`, `seek_listed`), under
//! loom. Run with
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test job_listed_index
//! (`make os-models-ledger` runs it and its negative controls). Without the cfg this file is empty.
//!
//! A job's list is changed under the job's lock, and in the take that makes it not empty the head's byte is set and then the chunk's count and its word's are
//! raised (and lowered after the byte is cleared in the take that empties it). A walk reads the word's count, the chunks' counts and the bytes with no lock, writes
//! nothing, then takes each listed job's lock. Models: a job listing while two walks run and another job listing and unlisting its one entry in the same chunk
//! (counts that move under the walks). Every interleaving ends with the entry listed under the first job found by a pass that runs after everything (**none is
//! lost**), each walk that began after the listing returned having found it, **whatever the other walk is doing** (the first protocol of this index, with
//! bits a walk cleared and looked at again, hid a job from a second walk), and the pass taking the lock of that job and no other (**none is retained**: a
//! job whose list emptied is not visited). Negative control: `fault-listed-stays` (the byte and the counts are left when the list empties: the walk takes the
//! lock of a job with nothing). There is no weak-order control: a walk reads nothing it needs to be ordered after a listing but what the lister's return
//! already gave it (the caller's own ordering, here the flag), so the counts' orderings cost no correctness.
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

fn builder(bound: usize) -> loom::model::Builder {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(bound);
    b
}

fn model(pagers: bool, walks: usize, bound: usize) {
    builder(bound).check(move || {
        let jobs = Jobs::new();
        let a = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let b = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        // (b listed and unlisted before the threads start: its counts have been up and down)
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
        let walkers: Vec<_> = (0..walks)
            .map(|_| {
                let (jobs, done) = (jobs.clone(), done.clone());
                thread::spawn(move || {
                    let listed_before = done.load(Ordering::Acquire);
                    let found = pass(&jobs, pagers);
                    if listed_before {
                        assert!(
                            found.contains(&obj(1)),
                            "a walk missed an entry listed before it began"
                        );
                    }
                })
            })
            .collect();
        adder.join().unwrap();
        churn.join().unwrap();
        for w in walkers {
            w.join().unwrap();
        }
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
fn a_walk_beside_a_listing_and_an_unlisting_loses_nothing_and_retains_nothing() {
    model(false, 1, 3);
}

#[test]
fn the_pagers_index_is_the_same() {
    model(true, 1, 3);
}

/// Two walks at once (the memory worker's death walk and a leak check): neither hides a job from the other.
#[test]
fn two_walks_at_once_lose_nothing() {
    model(false, 2, 1);
}
