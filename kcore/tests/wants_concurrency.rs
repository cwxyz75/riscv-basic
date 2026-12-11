//! ODV2: a request to move a source to a file (`kcore::deferred::Wants`, the kernel's `SRC_WANTS`) is made from any context with no lock and taken by the device
//! worker: `ask` stores the file and then sets the source in the set; `take` takes a source out of the set and then loads the file. A requester asks for file 1 and
//! then for file 2 while the worker takes; **after the requester is done and the worker's last pass, the file the worker last acted on is 2** (the latest ask is
//! never lost, and never acted on as an older one), and a source withdrawn before the worker loads its file is taken with none.
//!
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test wants_concurrency --target-dir target/shuttle
//! Negative control (must FAIL): `--features fault-wants-set-first` (the source set, then the file stored: a take between the two acts on file 1 and the ask
//! for file 2 is never acted on).
#![cfg(shuttle)]
use kcore::deferred::Wants;
use shuttle::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use shuttle::sync::{Arc, Mutex};
use shuttle::thread;

const SRC: usize = 3;
const NONE: usize = usize::MAX;

#[test]
fn the_latest_ask_is_the_one_acted_on() {
    shuttle::check_random(
        || {
            let w = Arc::new(Wants::new(8));
            let acted = Arc::new(AtomicUsize::new(NONE));
            let done = Arc::new(AtomicBool::new(false));
            let requester = {
                let (w, done) = (w.clone(), done.clone());
                thread::spawn(move || {
                    w.ask(SRC, 1);
                    thread::yield_now();
                    w.ask(SRC, 2);
                    done.store(true, Ordering::Release);
                })
            };
            let worker = {
                let (w, acted, done) = (w.clone(), acted.clone(), done.clone());
                thread::spawn(move || loop {
                    let finished = done.load(Ordering::Acquire);
                    while let Some((s, f)) = w.take() {
                        assert_eq!(s, SRC);
                        if let Some(f) = f {
                            acted.store(f, Ordering::SeqCst);
                        }
                    }
                    if finished {
                        break; // (a pass that began after the last ask)
                    }
                    thread::yield_now();
                })
            };
            requester.join().unwrap();
            worker.join().unwrap();
            assert_eq!(
                acted.load(Ordering::SeqCst),
                2,
                "the worker's last act is the latest ask"
            );
            assert!(!w.any(), "no request is left");
        },
        5000,
    );
}

#[test]
fn a_withdrawn_request_is_taken_with_no_file() {
    shuttle::check_random(
        || {
            let w = Arc::new(Wants::new(8));
            w.ask(SRC, 1);
            let t = {
                let w = w.clone();
                thread::spawn(move || w.withdraw(SRC))
            };
            let got = w.take();
            t.join().unwrap();
            // (the take came before or after the withdraw: the file, or none; never a file after the withdraw has completed)
            assert!(matches!(got, Some((SRC, Some(1) | None))));
            // a take that begins after the withdraw finds no file
            w.ask(SRC, 5);
            w.withdraw(SRC);
            assert_eq!(w.take(), Some((SRC, None)));
        },
        200,
    );
}

/// The kernel's `run_source_moves` against `move_here`: the worker takes the request (no lock), then enters the source's section and acts only if the request is
/// still its file (`Wants::still`); `move_here` moves under the same section and withdraws. Whatever the order, **an explicit move that completed after the
/// worker's take is the last word**: the source is never moved on to the asked file afterwards.
/// Negative control `fault-wants-check-outside` (the check made before the section is entered: the explicit move lands between check and act).
#[test]
fn an_explicit_move_after_the_take_is_the_later_word() {
    shuttle::check_random(
        || {
            let w = Arc::new(Wants::new(8));
            let place = Arc::new(Mutex::new(0usize)); // (where the source is; the section is the lock)
            w.ask(SRC, 1);
            let worker = {
                let (w, place) = (w.clone(), place.clone());
                thread::spawn(move || {
                    let Some((s, Some(f))) = w.take() else { return };
                    let outside = cfg!(feature = "fault-wants-check-outside");
                    let ok_before = w.still(s, f);
                    thread::yield_now();
                    let mut p = place.lock().unwrap();
                    if if outside { ok_before } else { w.still(s, f) } {
                        *p = f;
                    }
                })
            };
            let explicit = {
                let (w, place) = (w.clone(), place.clone());
                thread::spawn(move || {
                    let mut p = place.lock().unwrap();
                    *p = 2;
                    w.withdraw(SRC);
                })
            };
            worker.join().unwrap();
            explicit.join().unwrap();
            // (the explicit move is the later word whenever the worker took before it withdrew: a section order worker-then-explicit ends on 2 too)
            assert_eq!(*place.lock().unwrap(), 2, "the explicit move's file stands");
        },
        5000,
    );
}
