//! AVR2 (OD416, INVARIANTS AR1): the hand-over of a read request's record between a closer, the enders of its pagers and its stepper, under loom and shuttle. The record
//! is [`Word`] itself (the production code); the pagers' `OBJ`s are mutexes, the request's links are a flag each pager's hold flips. **Whatever the interleaving: the record
//! is freed exactly once, nobody touches it after it is freed, and no request is left that nobody frees.**
//!
//! Scenarios (each with the closer): (1) a registered request, its pager's ender completes it or steps it to the next page; (2) the same with the next pager's ender too
//! (three threads: a request that moves from one pager to another while it is closed); (3) a request in its first step (the creating call's), which completes or registers;
//! (4) a request whose pager's body goes away under the closer (its destroyer ends every node).
//!
//! Negative controls (must FAIL, each a feature of kcore): `fault-aread-complete-closed` (a stepper completes a closed request: nobody frees it),
//! `fault-aread-register-closed` (a stepper registers a closed request: it is linked and nobody frees it), `fault-aread-free-stepping` (the closer frees a request a step is
//! running: a touch after the free, or a second free).
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test aread_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test aread_loom --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::aread::{Close, Word};
use std::sync::Arc;

#[cfg(loom)]
use loom::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    },
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Mutex,
    },
    thread,
};

fn explore(f: impl Fn() + Send + Sync + 'static) {
    #[cfg(loom)]
    {
        let mut b = loom::model::Builder::new();
        b.preemption_bound = Some(3);
        b.check(f);
    }
    #[cfg(shuttle)]
    {
        let f = Arc::new(f);
        let g = f.clone();
        shuttle::check_random(move || f(), 3000);
        shuttle::check_pct(move || g(), 3000, 3);
    }
}

/// The request as the model sees it: the state word, the pager it is registered with and whether its node is linked there (both changed under that pager's lock), and the
/// record's life.
struct Req {
    word: Word,
    pager: AtomicUsize,
    linked: [AtomicBool; 2],
    alive: AtomicBool,
    frees: AtomicUsize,
    /// The two pagers' mutexes and whether each pager's body has gone.
    locks: [Mutex<()>; 2],
    gone: [AtomicBool; 2],
}

impl Req {
    fn new(word: Word, registered_with: Option<usize>) -> Arc<Req> {
        let r = Arc::new(Req {
            word,
            pager: AtomicUsize::new(registered_with.unwrap_or(0)),
            linked: [
                AtomicBool::new(registered_with == Some(0)),
                AtomicBool::new(registered_with == Some(1)),
            ],
            alive: AtomicBool::new(true),
            frees: AtomicUsize::new(0),
            locks: [Mutex::new(()), Mutex::new(())],
            gone: [AtomicBool::new(false), AtomicBool::new(false)],
        });
        r
    }

    /// A touch of the record: it must be there.
    fn touch(&self) {
        assert!(
            self.alive.load(Ordering::SeqCst),
            "a request touched after its free"
        );
    }

    /// The one free: once.
    fn free(&self) {
        self.touch();
        self.alive.store(false, Ordering::SeqCst);
        assert_eq!(self.frees.fetch_add(1, Ordering::SeqCst), 0, "freed twice");
    }

    /// An ender of pager `i`, with no lock held after its hold: unlinks the node if it is linked there and takes the request, then steps it: `next` is the pager it waits for
    /// next, or none (it completes).
    fn ender(&self, i: usize, next: Option<usize>) {
        let took = {
            let _g = self.locks[i].lock().unwrap();
            if self.linked[i].load(Ordering::SeqCst) {
                self.touch();
                self.linked[i].store(false, Ordering::SeqCst);
                self.word.take();
                true
            } else {
                false
            }
        };
        if took {
            self.step(next);
        }
    }

    /// A step of a request this thread owns (STEPPING).
    fn step(&self, next: Option<usize>) {
        self.touch();
        if self.word.is_closed() {
            return self.free();
        }
        match next {
            Some(j) => {
                // (`ReadReq::set_pager` before the hold that registers: a closer that reads the registered word reads this pager)
                self.pager.store(j, Ordering::SeqCst);
                let linked = {
                    let _g = self.locks[j].lock().unwrap();
                    self.touch();
                    if self.word.register() {
                        self.linked[j].store(true, Ordering::SeqCst);
                        true
                    } else {
                        false
                    }
                };
                // (linked: the request is the pager's, and this thread touches nothing of it any more)
                if !linked {
                    self.free();
                }
            }
            None => {
                self.touch();
                if !self.word.complete() {
                    self.free();
                }
                // (complete: nothing of the record is touched after it)
            }
        }
    }

    /// The close.
    fn close(&self) {
        let r = self.word.close(
            || {
                self.touch();
                self.pager.load(Ordering::SeqCst)
            },
            |p, mark| {
                let _g = self.locks[p].lock().unwrap();
                if self.gone[p].load(Ordering::SeqCst) {
                    return None;
                }
                self.touch();
                if mark() {
                    assert!(
                        self.linked[p].load(Ordering::SeqCst),
                        "a registered request is linked"
                    );
                    self.linked[p].store(false, Ordering::SeqCst);
                    Some(true)
                } else {
                    Some(false)
                }
            },
        );
        if matches!(r, Close::Free | Close::Unlinked) {
            self.free();
        }
    }

    /// The pager `i`'s body is destroyed: it is gone to every closer, then its destroyer ends every node it holds, with the step that follows.
    fn destroy(&self, i: usize, next: Option<usize>) {
        {
            let _g = self.locks[i].lock().unwrap();
            self.gone[i].store(true, Ordering::SeqCst);
        }
        // (the body is the destroyer's now: no lock: what it holds is the closers' and the stepper's no more)
        let took = {
            let _g = self.locks[i].lock().unwrap();
            if self.linked[i].load(Ordering::SeqCst) {
                self.touch();
                self.linked[i].store(false, Ordering::SeqCst);
                self.word.take();
                true
            } else {
                false
            }
        };
        if took {
            self.step(next);
        }
    }

    fn end_state(&self, registered_ok: bool) {
        let frees = self.frees.load(Ordering::SeqCst);
        if registered_ok && frees == 0 {
            // (a request that is closed is never left linked: its node is linked nowhere, and somebody freed it)
            panic!("a closed request nobody freed");
        }
        assert_eq!(frees, 1, "freed exactly once");
        assert!(
            !self.linked[0].load(Ordering::SeqCst) && !self.linked[1].load(Ordering::SeqCst),
            "no node left linked"
        );
    }
}

/// (1) Registered with pager 0; the closer against pager 0's ender, which completes the request.
#[test]
fn a_close_against_the_end_of_a_registered_request() {
    explore(|| {
        let r = Req::new(Word::stepping(), None);
        // (a request registered by its creating call's step)
        r.locks[0]
            .lock()
            .map(|_g| {
                assert!(r.word.register());
                r.linked[0].store(true, Ordering::SeqCst);
            })
            .unwrap();
        let (a, b) = (r.clone(), r.clone());
        let t1 = thread::spawn(move || a.close());
        let t2 = thread::spawn(move || b.ender(0, None));
        t1.join().unwrap();
        t2.join().unwrap();
        // (the close was made: either the closer unlinked and freed it, or the ender's step freed it)
        r.end_state(true);
    });
}

/// (2) Registered with pager 0; the closer, pager 0's ender (which steps the request on to pager 1) and pager 1's ender (which completes it).
#[test]
fn a_close_against_a_request_that_moves_from_one_pager_to_the_next() {
    explore(|| {
        let r = Req::new(Word::stepping(), None);
        {
            let _g = r.locks[0].lock().unwrap();
            assert!(r.word.register());
            r.linked[0].store(true, Ordering::SeqCst);
        }
        let (a, b, c) = (r.clone(), r.clone(), r.clone());
        let t1 = thread::spawn(move || a.close());
        let t2 = thread::spawn(move || b.ender(0, Some(1)));
        let t3 = thread::spawn(move || c.ender(1, None));
        t1.join().unwrap();
        t2.join().unwrap();
        t3.join().unwrap();
        // (pager 1's ender may have come before the request was there: it is left for nobody, but the closer then freed it or its stepper did)
        let frees = r.frees.load(Ordering::SeqCst);
        if frees == 0 {
            // (not closed in time to be found: it completed, or it waits registered with pager 1 and the closer's mark found it: not reached, the close always marks)
            panic!("a closed request nobody freed");
        }
        assert_eq!(frees, 1);
    });
}

/// (3) A request in its first step (STEPPING, the creating call's): the closer against the step that completes it, and against the step that registers it.
#[test]
fn a_close_against_the_first_step() {
    explore(|| {
        let r = Req::new(Word::stepping(), None);
        let (a, b) = (r.clone(), r.clone());
        let t1 = thread::spawn(move || a.close());
        let t2 = thread::spawn(move || b.step(None));
        t1.join().unwrap();
        t2.join().unwrap();
        r.end_state(true);
    });
    explore(|| {
        let r = Req::new(Word::stepping(), None);
        let (a, b) = (r.clone(), r.clone());
        let t1 = thread::spawn(move || a.close());
        let t2 = thread::spawn(move || b.step(Some(0)));
        t1.join().unwrap();
        t2.join().unwrap();
        r.end_state(true);
    });
}

/// (4) The pager's body goes away under the closer: its destroyer ends the node, and the step that follows frees a closed request.
#[test]
fn a_close_against_the_destruction_of_the_pager() {
    explore(|| {
        let r = Req::new(Word::stepping(), None);
        {
            let _g = r.locks[0].lock().unwrap();
            assert!(r.word.register());
            r.linked[0].store(true, Ordering::SeqCst);
        }
        let (a, b) = (r.clone(), r.clone());
        let t1 = thread::spawn(move || a.close());
        let t2 = thread::spawn(move || b.destroy(0, None));
        t1.join().unwrap();
        t2.join().unwrap();
        r.end_state(true);
    });
}
