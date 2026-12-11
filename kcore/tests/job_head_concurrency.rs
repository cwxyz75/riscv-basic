//! JBO1 (OD336 (2)): a job's `direct` count and its object's structure reference under the concurrency checkers. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test job_head_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test job_head_concurrency
//! (`make os-models-loom` and `make os-models-shuttle-runs` run them, and the negative control `fault-jobhead-unretained` under each). Without either cfg
//! this file is empty.
//!
//! The model: one job whose object is a counted reference (`refs`, starting at 2: a handle in each of two tables, each table's `HT` a mutex) and a
//! `destroyed` flag. Two creators, one per table, each resolve their handle under their table's `HT` and take the 0 -> 1 step there (`JobHeads::up`,
//! its reference taken from the handle), then end their process (`JobHeads::down`, releasing the structure reference at 0); a third thread closes
//! both handles. (Two tables: the creations of one table are serialized by its `HT`, so only creators in two tables race each other's 0 -> 1.) Checked at every step: no reference is
//! taken to a destroyed object, no release takes the count below 0, the object is never destroyed while `direct > 0`; and when everything is done,
//! no reference is left (no structure reference leaked) and the object is gone, or, with one process kept, exactly the structure reference is left.
#![cfg(any(loom, shuttle))]

use kcore::job::JobId;
use kcore::jobhead::{Held, JobHeads};
use kcore::sync::{AtomicBool, AtomicU32, Ordering};

#[cfg(loom)]
use loom::{
    sync::{Arc, Mutex},
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{Arc, Mutex},
    thread,
};

const J: u32 = 1;

struct Model {
    heads: JobHeads,
    /// The object's counted references: its handle and its structure reference (and a creation's, for a moment).
    refs: AtomicU32,
    destroyed: AtomicBool,
    /// Each table's `HT`, and whether its handle is still in it.
    ht: [Mutex<bool>; 2],
}

impl Model {
    fn new() -> Model {
        Model {
            heads: JobHeads::new(),
            refs: AtomicU32::new(2),
            destroyed: AtomicBool::new(false),
            ht: [Mutex::new(true), Mutex::new(true)],
        }
    }

    fn job() -> JobId {
        JobId::from_index(J)
    }

    fn retain(&self) {
        assert!(
            !self.destroyed.load(Ordering::SeqCst),
            "a reference taken to a destroyed object"
        );
        let was = self.refs.fetch_add(1, Ordering::SeqCst);
        assert!(was > 0, "a reference taken to an object with none");
    }

    fn release(&self) {
        let was = self.refs.fetch_sub(1, Ordering::SeqCst);
        assert!(was > 0, "a release below 0 references");
        if was == 1 {
            assert_eq!(
                self.heads.direct(Self::job()),
                0,
                "the job's object destroyed while the job has a process"
            );
            self.destroyed.store(true, Ordering::SeqCst);
        }
    }

    /// A `process_create` in the job through the handle: resolved, and the 0 -> 1 step taken, under `HT`. False: BAD_HANDLE (the close came first).
    fn create(&self, t: usize) -> bool {
        let ht = self.ht[t].lock().unwrap();
        if !*ht {
            return false;
        }
        let ok = self.heads.up(
            Self::job(),
            &mut || {
                self.retain();
                Held::Retained
            },
            &mut || self.release(),
        );
        drop(ht);
        assert!(ok, "a creation through a live handle is counted");
        true
    }

    /// The process's teardown end: the count down, and the structure reference released at 0.
    fn end(&self) {
        if self.heads.down(Self::job()) {
            self.release();
        }
    }

    /// `handle_close` of the job's handle in table `t`.
    fn close(&self, t: usize) {
        let mut ht = self.ht[t].lock().unwrap();
        let had = core::mem::replace(&mut *ht, false);
        drop(ht);
        if had {
            self.release();
        }
    }
}

/// Two creators (one per table) that each make a process and end it, and the closes of both handles, in every order: nothing destroyed while counted, nothing leaked.
fn create_end_close() {
    let m = Arc::new(Model::new());
    let creators: Vec<_> = (0..2)
        .map(|t| {
            let m = m.clone();
            thread::spawn(move || {
                if m.create(t) {
                    m.end();
                }
            })
        })
        .collect();
    let closer = {
        let m = m.clone();
        thread::spawn(move || {
            m.close(0);
            m.close(1);
        })
    };
    for c in creators {
        c.join().unwrap();
    }
    closer.join().unwrap();
    assert_eq!(m.heads.direct(Model::job()), 0);
    assert_eq!(
        m.refs.load(Ordering::SeqCst),
        0,
        "a structure reference was leaked"
    );
    assert!(m.destroyed.load(Ordering::SeqCst));
}

/// One creator keeps its process, the other makes and ends one, and both handles are closed: exactly one reference is left, the structure reference,
/// until the kept process ends.
fn one_process_kept() {
    let m = Arc::new(Model::new());
    let keeper = {
        let m = m.clone();
        thread::spawn(move || m.create(0))
    };
    let churn = {
        let m = m.clone();
        thread::spawn(move || {
            if m.create(1) {
                m.end();
            }
        })
    };
    let closer = {
        let m = m.clone();
        thread::spawn(move || {
            m.close(0);
            m.close(1);
        })
    };
    let kept = keeper.join().unwrap();
    churn.join().unwrap();
    closer.join().unwrap();
    if kept {
        assert_eq!(m.heads.direct(Model::job()), 1);
        assert_eq!(
            m.refs.load(Ordering::SeqCst),
            1,
            "a job with a process and no handle holds exactly its structure reference"
        );
        assert!(!m.destroyed.load(Ordering::SeqCst));
        m.end();
    }
    assert_eq!(m.refs.load(Ordering::SeqCst), 0);
    assert!(m.destroyed.load(Ordering::SeqCst));
}

/// Three threads and two locks: bounded to three preemptions (the negative control's races need two), so a run stays within the models job's budget.
#[cfg(loom)]
fn bounded() -> loom::model::Builder {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b
}

#[cfg(loom)]
#[test]
fn loom_create_end_close() {
    bounded().check(create_end_close);
}

#[cfg(loom)]
#[test]
fn loom_one_process_kept() {
    bounded().check(one_process_kept);
}

/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run,
/// not on most. Each seed is one schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the fault, replayed with
/// `check_random_with_seed(.., seed, 1)`. Without the fault they are a few more schedules of the search. A seed names a schedule of this model over
/// this code: when a change moves the schedules and a control is no longer caught (`scripts/neg_control.sh` says so), run the control's command
/// with the fault, take the new "failing seed" lines from its output and put them here.
#[cfg(shuttle)]
fn known_schedules(f: impl Fn() + Send + Sync + 'static, seeds: &[u64]) {
    let f = std::sync::Arc::new(f);
    for &seed in seeds {
        let f = f.clone();
        shuttle::check_random_with_seed(move || f(), seed, 1);
    }
}

#[cfg(shuttle)]
#[test]
fn shuttle_create_end_close() {
    shuttle::check_random(create_end_close, 5000);
}

#[cfg(shuttle)]
#[test]
fn shuttle_one_process_kept() {
    // (`fault-jobhead-unretained`)
    known_schedules(
        one_process_kept,
        &[17652687504201157694, 15340042075234317191],
    );
    shuttle::check_random(one_process_kept, 5000);
}
