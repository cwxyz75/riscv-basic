//! AVR2 (OD416, INVARIANTS AR1): read requests against the events that end their waits and against their close, under shuttle, with **the real index** (`kcore::pager`'s
//! rules over `klock::waitlist`'s `WaitIndex`, in a `PagerIndex` under a mutex that stands for the pager's `OBJ`), **the real state word and records** (`kcore::aread`), and a
//! page whose presence is a flag under a second mutex (the page's family, `VMO`, taken under the pager's). The steps are `ksys::aread::step`'s protocol (the kernel's own
//! function needs the whole machine and one thread of control; this is its decision structure, line for line: the closed mark first, the result of the wait that ended, the read,
//! the registration in the one hold of the pager's lock that looked at the page, the last move that frees instead when the mark is set).
//!
//! * **Steppers**: the creating calls' first steps of two requests on one page.
//! * **A supplier**: the page becomes present (the family's lock), **then** the waits of the page end (the pager's), and each request it unlinked is stepped by it.
//! * **A failer**: the waits of the page end with a failure; the page is supplied after (a pager that failed a page and supplied it later).
//! * **A death**: the pager's end goes: no new wait registers, every waiter is ended `PEER_CLOSED`, and the closers find the pager gone.
//! * **A closer** per request: `Word::close` with the pager's lock for the unlinking.
//!
//! Checked at the end of every schedule: each request is freed exactly once (when it was closed), never touched after it is freed, never left linked; a request nobody closed
//! is complete (never pending for ever: a lost wake is a request left registered), with the supply's `OK`, the failure, or `PEER_CLOSED` as its outcome; no signal is raised by a
//! step that did not complete the request. Negative controls (each must FAIL this test): `--features fault-aread-no-relook` (a registration that does not look at the page again
//! under the family's lock: a lost wake), and the word's three (`fault-aread-complete-closed`, `fault-aread-register-closed`, `fault-aread-free-stepping`).
//!
//!   cargo test -p ksys --test aread_concurrency   (shuttle is a dependency of the test, not a cfg)
use abi::status::Status;
use kcore::aread::{Close, ReadReq};
use kcore::aspace::VmoRef;
use kcore::job::JobId;
use kcore::pager::{self, PagerIndex, Woken, BATCH};
use klock::waitlist::{free_req, req_at, with_index_host, WaitIndex};
use shuttle::sync::Mutex;
use shuttle::thread;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::Arc;

const NO_RELOOK: bool = cfg!(feature = "fault-aread-no-relook");
const UID: u64 = 5;

fn vmo() -> VmoRef {
    VmoRef { id: UID, uid: UID }
}

struct Pager {
    idx: PagerIndex,
    /// The pager's end is gone: nothing registers (`PEER_CLOSED`).
    dead: bool,
    /// Its object is destroyed: a closer finds no pager (`with_pager` is `None`).
    gone: bool,
}

struct World {
    pager: Mutex<Pager>,
    page: Mutex<bool>,
    /// The records' addresses, their frees and whether each has been freed (a touch of one is a failure), and the signals raised.
    reqs: Vec<usize>,
    frees: Vec<AtomicUsize>,
    dead: Vec<AtomicBool>,
    signals: Vec<AtomicUsize>,
}

fn world(n: usize) -> Arc<World> {
    let mut reqs = vec![];
    for i in 0..n {
        let seed = kcore::aread::Seed {
            vmo: vmo(),
            offset: 0,
            job: JobId::ROOT,
            kbytes: 0,
            ibytes: 0,
            tid: 10 + i as u64,
            prio: 3,
            buf: kcore::aread::buffer(8).unwrap(),
        };
        let cell = kcore::fbox::FBox::<ReadReq>::room()
            .unwrap()
            .fill_with(move || ReadReq::from_seed(seed));
        cell.bind();
        reqs.push(kcore::aread::leak(cell));
    }
    Arc::new(World {
        pager: Mutex::new(Pager {
            idx: PagerIndex::default(),
            dead: false,
            gone: false,
        }),
        page: Mutex::new(false),
        frees: reqs.iter().map(|_| AtomicUsize::new(0)).collect(),
        dead: reqs.iter().map(|_| AtomicBool::new(false)).collect(),
        signals: reqs.iter().map(|_| AtomicUsize::new(0)).collect(),
        reqs,
    })
}

impl World {
    /// The record of request `i`, which nobody may have freed.
    fn rq(&self, i: usize) -> &ReadReq {
        assert!(
            !self.dead[i].load(SeqCst),
            "request {i}: touched after it was freed"
        );
        req_at(self.reqs[i])
    }
    fn index_of(&self, addr: usize) -> usize {
        self.reqs.iter().position(|&a| a == addr).unwrap()
    }
    /// The one free.
    fn free(&self, i: usize) {
        let r = self.rq(i);
        assert!(!r.node.is_linked(), "request {i}: freed while linked");
        assert_eq!(
            self.frees[i].fetch_add(1, SeqCst),
            0,
            "request {i}: freed twice"
        );
        self.dead[i].store(true, SeqCst);
    }
    /// The step's last move: the outcome, then COMPLETE (the signal), or the free of a request closed meanwhile. Nothing of the record is touched after `complete`.
    fn finish(&self, i: usize, o: pager::Outcome) {
        let r = self.rq(i);
        r.set_outcome(o);
        if r.word().complete() {
            self.signals[i].fetch_add(1, SeqCst);
        } else {
            self.free(i);
        }
    }
    /// One step of request `i`, owned by the caller (its word says STEPPING).
    fn step(&self, i: usize) {
        loop {
            let r = self.rq(i);
            if r.word().is_closed() {
                self.free(i);
                return;
            }
            if let Some(res) = r.node.result() {
                r.node.clear_result();
                if let Err(s) = res {
                    self.finish(i, Err(s));
                    return;
                }
            }
            if *self.page.lock().unwrap() {
                self.finish(i, Ok(()));
                return;
            }
            let mut p = self.pager.lock().unwrap();
            if p.dead {
                drop(p);
                self.finish(i, Err(Status::PeerClosed));
                return;
            }
            // (the look at the page, in the hold that registers)
            if !NO_RELOOK && *self.page.lock().unwrap() {
                drop(p);
                continue;
            }
            if !r.word().register() {
                drop(p);
                self.free(i);
                return;
            }
            r.node.set_key(vmo(), 0);
            with_index_host(&mut p.idx, |l| pager::link(l, WaitIndex::id_of(&r.node)));
            // (nothing of the record from here: an ender's)
            return;
        }
    }
    /// An ender: end the waits of the page (`result`), then step what it unlinked.
    fn end_page(&self, result: u32) {
        let mut out = [Woken::default(); BATCH];
        let n = {
            let mut p = self.pager.lock().unwrap();
            with_index_host(&mut p.idx, |l| {
                pager::end_pages(l, (UID, 0, 1), result, &mut out)
            })
        };
        for w in &out[..n] {
            self.step(self.index_of(w.req));
        }
    }
    fn supply(&self) {
        *self.page.lock().unwrap() = true;
        self.end_page(pager::encode(Ok(())));
    }
    fn fail_then_supply(&self) {
        self.end_page(pager::encode(Err(Status::TimedOut)));
        self.supply();
    }
    /// The pager's death: the end goes (nothing registers), the object is destroyed, and every waiter it holds is ended.
    fn death(&self) {
        {
            let mut p = self.pager.lock().unwrap();
            p.dead = true;
            p.gone = true;
        }
        loop {
            let mut out = [Woken::default(); BATCH];
            let n = {
                let mut p = self.pager.lock().unwrap();
                with_index_host(&mut p.idx, |l| {
                    pager::end_all(l, pager::encode(Err(Status::PeerClosed)), &mut out)
                })
            };
            if n == 0 {
                return;
            }
            for w in &out[..n] {
                self.step(self.index_of(w.req));
            }
        }
    }
    /// The close of request `i`'s handle: the word's close, with the pager's lock for the unlinking.
    fn close(&self, i: usize) {
        let r = self.rq(i);
        let res = r.word().close(
            || (),
            |(), mark| {
                let mut p = self.pager.lock().unwrap();
                if p.gone {
                    return None;
                }
                if !mark() {
                    return Some(false);
                }
                with_index_host(&mut p.idx, |l| l.remove_own(&r.node));
                Some(true)
            },
        );
        match res {
            Close::Free | Close::Unlinked => self.free(i),
            Close::Handed => {}
        }
    }
    /// The end of a schedule: nothing is linked, and every record is freed (the closed ones were freed once; the others are closed now, which frees them).
    fn check(&self, closed: &[bool], outcomes: &[Option<u32>]) {
        {
            let p = self.pager.lock().unwrap();
            assert_eq!(p.idx.waiters, 0, "a node is left in the index");
        }
        for i in 0..self.reqs.len() {
            if closed[i] {
                assert_eq!(
                    self.frees[i].load(SeqCst),
                    1,
                    "request {i}: closed and not freed once"
                );
                assert!(self.signals[i].load(SeqCst) <= 1);
            } else {
                let r = self.rq(i);
                assert!(
                    r.is_complete(),
                    "request {i} is left pending (a lost wake): state {}",
                    r.word().state()
                );
                assert_eq!(self.signals[i].load(SeqCst), 1, "request {i}: one signal");
                assert_eq!(self.frees[i].load(SeqCst), 0);
                let got = pager::encode(r.outcome().unwrap());
                let ok = outcomes.iter().flatten().any(|&o| o == got);
                assert!(ok, "request {i}: outcome {got} is not one the events gave");
                // (the owner's close of a complete request frees it)
                self.close(i);
                assert_eq!(self.frees[i].load(SeqCst), 1);
            }
            free_req(self.reqs[i]);
        }
    }
}

fn explore(f: impl Fn() + Send + Sync + 'static) {
    let n = if cfg!(miri) { 20 } else { 3000 };
    let f = Arc::new(f);
    let g = f.clone();
    shuttle::check_random(move || f(), n);
    shuttle::check_pct(move || g(), n, 3);
}

/// An ender's thread.
type Ender = Box<dyn FnOnce(&World) + Send>;

fn run(w: &Arc<World>, steppers: &[usize], enders: Vec<Ender>, closers: &[usize]) {
    let mut hs = vec![];
    for &i in steppers {
        let w = w.clone();
        hs.push(thread::spawn(move || w.step(i)));
    }
    for e in enders {
        let w = w.clone();
        hs.push(thread::spawn(move || e(&w)));
    }
    for &i in closers {
        let w = w.clone();
        hs.push(thread::spawn(move || w.close(i)));
    }
    for h in hs {
        h.join().unwrap();
    }
}

fn ok() -> Option<u32> {
    Some(pager::encode(Ok(())))
}

/// Two requests on one page, a supplier: both end `OK`, however the first steps and the supply interleave (and a registration that does not look again loses the wake).
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn two_requests_on_one_page_and_a_supplier() {
    explore(|| {
        let w = world(2);
        run(&w, &[0, 1], vec![Box::new(|w| w.supply())], &[]);
        w.check(&[false, false], &[ok()]);
    });
}

/// The page is failed, then supplied: each request ends with the failure or `OK`, never pending.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn a_failed_page_then_supplied() {
    explore(|| {
        let w = world(2);
        run(&w, &[0, 1], vec![Box::new(|w| w.fail_then_supply())], &[]);
        w.check(
            &[false, false],
            &[ok(), Some(pager::encode(Err(Status::TimedOut)))],
        );
    });
}

/// The pager dies: each request ends `PEER_CLOSED`.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn a_pager_death() {
    explore(|| {
        let w = world(2);
        run(&w, &[0, 1], vec![Box::new(|w| w.death())], &[]);
        w.check(
            &[false, false],
            &[Some(pager::encode(Err(Status::PeerClosed)))],
        );
    });
}

/// Two requests, a supplier and a closer of each: each is freed once, none stays linked.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn closers_against_a_supplier() {
    explore(|| {
        let w = world(2);
        // (the closers run after the creating calls: a handle exists once the request is made, so the close may come at any point of the first step)
        run(&w, &[0, 1], vec![Box::new(|w| w.supply())], &[0, 1]);
        w.check(&[true, true], &[]);
    });
}

/// A supplier, a failer, a death and a closer of one of two requests: the closed one is freed once, the other ends with an outcome one of the events gave.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn every_ender_and_a_closer() {
    explore(|| {
        let w = world(2);
        run(
            &w,
            &[0, 1],
            vec![Box::new(|w| w.fail_then_supply()), Box::new(|w| w.death())],
            &[0],
        );
        w.check(
            &[true, false],
            &[
                ok(),
                Some(pager::encode(Err(Status::TimedOut))),
                Some(pager::encode(Err(Status::PeerClosed))),
            ],
        );
    });
}

/// A closer against the pager's death: the closer finds the pager gone, or the destroyer finds the request closed: freed once either way.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn a_closer_against_the_death() {
    explore(|| {
        let w = world(2);
        run(&w, &[0, 1], vec![Box::new(|w| w.death())], &[0, 1]);
        w.check(&[true, true], &[]);
    });
}

/// No event at all: the requests wait for ever for a page nobody supplies, and the only end is the closer's. Each is freed once whether the close came before the first step's
/// registration (the stepper frees), after it (the closer unlinks it), or in between.
#[test]
#[cfg_attr(miri, ignore = "shuttle's coroutine stacks do not run under Miri")]
fn closers_alone() {
    explore(|| {
        let w = world(2);
        run(&w, &[0, 1], vec![], &[0, 1]);
        w.check(&[true, true], &[]);
    });
}
