//! `SchedSmp::begin_offline` under the shuttle checker (SFU3, the KSC5 review's nit): the refusal "the last online hart" is exact under any interleaving of callers. The
//! old call took the online count down first and gave it back when a thread was pinned to the hart, so a second call that read the count in between was refused
//! for a hart that stayed online (`BadState` with two harts online). The call now decides every refusal that depends on the hart with its run-queue lock held
//! and takes the count down only for a call that succeeds. Run by `make os-models` with `RUSTFLAGS="--cfg shuttle"`; without the cfg this file is empty.
#![cfg(shuttle)]

use kcore::sched2::{Error, FixedPrio, HartRq, SchedAttr};
use kcore::sched_smp::{Rqs, Sched2, Table};
use shuttle::sync::{Arc, Mutex, MutexGuard};
use shuttle::thread;

fn attr(prio: u8) -> SchedAttr {
    SchedAttr { prio, rr: false }
}

struct ShuttleRqs {
    rq: Vec<Mutex<HartRq<FixedPrio>>>,
    table: Mutex<Table>,
}

impl Rqs<FixedPrio> for ShuttleRqs {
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

impl kcore::sched_smp::ModelRqs<FixedPrio> for ShuttleRqs {
    fn insert(&self, tid: u64, home: std::sync::Arc<kcore::sched2::Home>) {
        self.table.lock().unwrap().insert(tid, home);
    }
    fn remove(&self, tid: u64) {
        self.table.lock().unwrap().remove(&tid);
    }
}

fn machine(harts: usize) -> Arc<Sched2<FixedPrio, ShuttleRqs>> {
    let rqs = ShuttleRqs {
        rq: (0..harts)
            .map(|_| Mutex::new(HartRq::new(FixedPrio::new())))
            .collect(),
        table: Mutex::new(Table::new()),
    };
    let s = Arc::new(Sched2::over_model(rqs));
    s.adopt_current_on(0, attr(20), None).unwrap();
    s
}

/// Two harts online, a thread pinned to hart 1: the call for hart 1 is refused, and the call for hart 0 (which leaves hart 1 online) passes, whatever the order and
/// the interleaving. (The old call, with the count lowered for a moment by the refused one, refused hart 0's as the last hart.)
#[test]
fn a_refusal_for_a_pinned_thread_never_refuses_another_hart() {
    shuttle::check_random(
        || {
            let s = machine(2);
            s.spawn_on(0, attr(10), Some(1)).unwrap();
            let (a, c) = (s.clone(), s.clone());
            let pinned = thread::spawn(move || a.begin_offline(1));
            let other = thread::spawn(move || c.begin_offline(0));
            assert_eq!(
                pinned.join().unwrap(),
                Err(Error::BadState),
                "hart 1 has a pinned thread"
            );
            assert_eq!(
                other.join().unwrap(),
                Ok(()),
                "hart 0 may go: hart 1 stays online (a spurious refusal)"
            );
        },
        3000,
    );
}

/// Three harts, three calls, one for each: exactly two pass (the last one online stays), and the count is the number of harts online afterwards.
#[test]
fn three_harts_two_go_offline_whatever_the_order() {
    shuttle::check_random(
        || {
            let s = machine(3);
            let hs: Vec<_> = (0..3)
                .map(|h| {
                    let s = s.clone();
                    thread::spawn(move || s.begin_offline(h))
                })
                .collect();
            let results: Vec<_> = hs.into_iter().map(|h| h.join().unwrap()).collect();
            assert_eq!(
                results.iter().filter(|r| r.is_ok()).count(),
                2,
                "{results:?}"
            );
            assert!(results
                .iter()
                .all(|r| r.is_ok() || *r == Err(Error::BadState)));
            assert_eq!((0..3).filter(|&h| s.is_scheduler_online(h)).count(), 1);
        },
        3000,
    );
}

/// OLF4 (P34): a creation of a thread pinned to hart 1 against the two halves of going offline: exactly one of the two wins, whatever the interleaving, and no
/// pinned thread is left on an offline hart.
#[test]
fn a_pin_racing_a_reservation_never_lands_on_a_hart_that_goes() {
    shuttle::check_random(
        || {
            let s = machine(2);
            let (a, b) = (s.clone(), s.clone());
            let call = thread::spawn(move || {
                a.offline_reserve(1).map(|()| {
                    thread::yield_now(); // (the kernel moves the hart's interrupt routes here)
                    a.offline_commit(1);
                })
            });
            let made = thread::spawn(move || b.spawn_on(0, attr(10), Some(1)).map(|_| ()));
            let (call, made) = (call.join().unwrap(), made.join().unwrap());
            assert!(
                call.is_ok() != made.is_ok(),
                "offline {call:?}, pinned creation {made:?}"
            );
            assert_eq!(s.is_scheduler_online(1), call.is_err());
        },
        3000,
    );
}
