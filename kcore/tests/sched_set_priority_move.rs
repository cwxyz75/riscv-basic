//! T375 follow-up: a priority set on a thread that another hart moves meanwhile is not lost. Two harts pull and yield threads between their queues while a third
//! party sets priorities on them: `set_priority_on` found the thread's hart, then took that hart's lock, and a move between the two answered `NoSuchThread` for a
//! thread that exists (the kernel ignores the answer, so a thread kept its old priority above the maximum its job gave it).
use kcore::sched2::{FixedPrio, HartRq, SchedAttr};
use kcore::sched_smp::{ModelRqs, Rqs, Sched2, Table};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Run queues behind real mutexes (one a hart, one for the table), so that harts can be threads of the test.
struct MRqs {
    rq: Vec<Mutex<HartRq<FixedPrio>>>,
    table: Mutex<Table>,
}

impl Rqs<FixedPrio> for MRqs {
    type Guard<'a> = MutexGuard<'a, HartRq<FixedPrio>>;
    fn len(&self) -> usize {
        self.rq.len()
    }
    fn lock(&self, x: usize) -> Self::Guard<'_> {
        self.rq[x].lock().unwrap()
    }
    fn home(&self, tid: u64) -> Option<usize> {
        self.table.lock().unwrap().get(&tid).map(|h| h.get())
    }
    fn count(&self) -> usize {
        self.table.lock().unwrap().len()
    }
    fn tids(&self) -> Vec<u64> {
        self.table.lock().unwrap().keys().copied().collect()
    }
}

impl ModelRqs<FixedPrio> for MRqs {
    fn insert(&self, tid: u64, home: std::sync::Arc<kcore::sched2::Home>) {
        self.table.lock().unwrap().insert(tid, home);
    }
    fn remove(&self, tid: u64) {
        self.table.lock().unwrap().remove(&tid);
    }
}

const THREADS: usize = 16;
const ROUNDS: usize = if cfg!(miri) { 50 } else { 60_000 };

#[test]
fn a_priority_set_on_a_thread_that_moves_between_harts_is_never_refused() {
    let rqs = MRqs {
        rq: (0..2)
            .map(|_| Mutex::new(HartRq::new(FixedPrio::new())))
            .collect(),
        table: Mutex::new(Table::new()),
    };
    let s = Arc::new(Sched2::over_model(rqs));
    let attr = SchedAttr {
        prio: 10,
        rr: false,
    };
    let tids: Vec<u64> = (0..THREADS)
        .map(|_| s.spawn_on(0, attr, None).unwrap())
        .collect();
    let bkl = Arc::new(Mutex::new(()));
    let stop = Arc::new(AtomicBool::new(false));
    let movers: Vec<_> = (0..2)
        .map(|h| {
            let (s, stop, bkl) = (s.clone(), stop.clone(), bkl.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let _g = bkl.lock().unwrap();
                    s.reschedule_on(h);
                    s.switched(h);
                    s.yield_on(h).ok();
                    s.switched(h);
                }
            })
        })
        .collect();
    let setters: Vec<_> = (0..3)
        .map(|k| {
            let (s, tids) = (s.clone(), tids.clone());
            std::thread::spawn(move || {
                let mut refused = 0;
                for i in 0..ROUNDS {
                    let prio = if (i + k) % 2 == 0 { 20 } else { 15 };
                    for &t in &tids {
                        if s.set_priority_on(0, t, prio).is_err() {
                            refused += 1;
                        }
                    }
                }
                refused
            })
        })
        .collect();
    let refused: usize = setters.into_iter().map(|h| h.join().unwrap()).sum();
    stop.store(true, Ordering::Relaxed);
    for m in movers {
        m.join().unwrap();
    }
    assert!(
        s.pulls() > 0,
        "no thread moved between the harts: the test shows nothing"
    );
    assert_eq!(refused, 0, "set_priority_on refused a thread that exists");
}
