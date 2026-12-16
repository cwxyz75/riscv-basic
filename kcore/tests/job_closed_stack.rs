//! KLIM10: the stack of jobs whose exception channel's user end closed (`JobHeads::note_closed`, `claim_closed`, `next_closed`) under loom. Run with
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test job_closed_stack
//! (`make os-models-ledger` runs it and its negative controls). Without the cfg this file is empty.
//!
//! The close that tells a job's kernel end its peer is gone stores the fact in the end (here a bool under a mutex: the end's `OBJ`) and then pushes the job: a
//! compare-and-swap of the job's own link from 0 (queued once), the next word, and a release compare-and-swap of the stack's head. A reaper takes the whole stack by
//! one swap, and for each job reads its next word, stores 0 in the link and **then** looks at the end (under the same mutex), taking the fact. Models: two
//! closers on different jobs and a reaper (the push onto a stack that is being claimed, the next words read through the head's chain), and a job closed
//! twice by one closer (a close refused because the job is queued is seen by the look that follows the claim's clearing of the link) with two reapers racing
//! for the list. Every interleaving ends with no fact left that nobody took (**no close is lost**), nothing left on the stack, and every link back to 0 (**none
//! is retained**: the job can be pushed again). Negative controls: `fault-closed-relaxed` (the head's compare-and-swap is relaxed: a reaper's swap need not see
//! the next word, and a job is dropped from the list) and `fault-closed-clear-late` (the link is cleared after the look: a close in between is refused and nobody
//! looks again).
#![cfg(loom)]

use kcore::job::JobId;
use kcore::jobhead::JobHeads;
use loom::sync::{Arc, Mutex};
use loom::thread;

struct World {
    heads: JobHeads,
    /// The fact each job's kernel end holds: its user end closed and nobody has taken it.
    closed: Vec<Mutex<bool>>,
}

impl World {
    fn new(jobs: u32) -> World {
        World {
            heads: JobHeads::with_slots(jobs),
            closed: (0..jobs).map(|_| Mutex::new(false)).collect(),
        }
    }

    /// A close of job `j`'s channel: the end's word, then the push (`Dying::peer_told`).
    fn close(&self, j: u32) {
        *self.closed[j as usize].lock().unwrap() = true;
        assert!(self.heads.note_closed(JobId::from_index(j)));
    }

    /// A reap: claim the stack, and for each job in it the look at its end (the fact taken). How many facts it took.
    fn reap(&self) -> usize {
        let mut cursor = self.heads.claim_closed();
        let mut took = 0;
        while let Some(j) = self.heads.next_closed(&mut cursor) {
            let mut g = self.closed[j.index() as usize].lock().unwrap();
            if *g {
                *g = false;
                took += 1;
            }
        }
        took
    }

    /// At quiescence: nothing is lost, nothing retained.
    fn check(&self) {
        // (a reap that runs after everything: one more look at whatever a late push left)
        self.reap();
        for (i, c) in self.closed.iter().enumerate() {
            assert!(!*c.lock().unwrap(), "the close of job {i} was lost");
        }
        assert!(!self.heads.closed_pending(), "the stack is empty");
        // (every link is back to 0: a push of any job is accepted and found by the next claim, exactly once)
        for i in 0..self.closed.len() as u32 {
            self.close(i);
        }
        let mut cursor = self.heads.claim_closed();
        let mut n = 0;
        while self.heads.next_closed(&mut cursor).is_some() {
            n += 1;
        }
        assert_eq!(n, self.closed.len(), "every job is pushed again, once");
        self.reap();
    }
}

fn builder() -> loom::model::Builder {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b
}

#[test]
fn two_closes_and_a_reap_lose_none() {
    builder().check(|| {
        let w = Arc::new(World::new(3));
        let a = {
            let w = w.clone();
            thread::spawn(move || w.close(0))
        };
        let b = {
            let w = w.clone();
            thread::spawn(move || w.close(1))
        };
        let c = {
            let w = w.clone();
            thread::spawn(move || {
                w.reap();
            })
        };
        a.join().unwrap();
        b.join().unwrap();
        c.join().unwrap();
        w.check();
    });
}

#[test]
fn a_job_closed_twice_beside_two_reapers_is_looked_at_after_its_last_close() {
    builder().check(|| {
        let w = Arc::new(World::new(2));
        let a = {
            let w = w.clone();
            thread::spawn(move || {
                // (a channel closes, is replaced and the replacement closes)
                w.close(0);
                w.close(0);
            })
        };
        let b = {
            let w = w.clone();
            thread::spawn(move || {
                w.reap();
            })
        };
        let c = {
            let w = w.clone();
            thread::spawn(move || {
                w.reap();
            })
        };
        a.join().unwrap();
        b.join().unwrap();
        c.join().unwrap();
        w.check();
    });
}
