//! ODV2: the placement word of a vector route (`kcore::iovec::RouteWords`: unplaced, requested for a file, taken by the worker, placed), driven by the writers' calls
//! (attach, end, regrant: under `AIA`, the model's `aia` mutex) and the lock-free ones (a first wait or acknowledgement claims the placement; the device worker takes
//! the request and makes the move under `AIA`; `interrupt_deliver_here` places the route itself). Two scenarios, shuttle:
//!
//! * **the explicit call is the later word**: a first wait on one hart claims the placement, the worker takes the request and moves the route under `AIA` if it is
//!   still taken (`RouteWords::still_taken`, checked inside the section of the move), and `interrupt_deliver_here` on another hart cancels (`mark_placed`) and then
//!   moves under `AIA`. Whatever the order, the route ends on the explicit call's hart, and no request is left. Negative control `fault-place-check-outside` (the
//!   worker checks the request is still its own in a take of its own, then moves): the worker's move comes after the explicit call's and wins.
//! * **the count of unplaced routes is exact**: a route ends and is regranted (a new generation of the same slot) while a first wait claims it and the worker
//!   fails a placement (`unplace`, asked again): at the end the count equals the routes whose word says unplaced. Negative control `fault-claim-no-count`.
//!
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test route_place_concurrency --target-dir target/shuttle
#![cfg(shuttle)]
use kcore::iovec::RouteWords;
use kcore::ipc::VectorRef;
use shuttle::sync::{Arc, Mutex};
use shuttle::thread;

const N: u32 = 1;
const FILE: u64 = 0x1000;

fn live(rw: &RouteWords, gen: u32) -> VectorRef {
    rw.write_for_models(N as usize, Some((gen, FILE)));
    let v = VectorRef { n: N, gen };
    rw.set_unplaced(v);
    v
}

/// The worker's step, as `place_vectors` makes it: the request taken, the move made under `AIA` if the request is still the worker's, the placement finished.
fn worker(rw: &RouteWords, aia: &Mutex<u16>) {
    while let Some((v, f)) = rw.next_request() {
        if cfg!(feature = "fault-place-check-outside") {
            if !rw.still_taken(v) {
                continue;
            }
            *aia.lock().unwrap() = f;
        } else {
            let mut at = aia.lock().unwrap();
            if !rw.still_taken(v) {
                continue;
            }
            *at = f;
        }
        let _ = rw.finish_place(v);
    }
}

/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run, not on
/// most (`fault-place-check-outside` was missed on 2 of 15 runs). Each seed is one schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the
/// fault, replayed with `check_random_with_seed(.., seed, 1)`. Without the fault they are a few more schedules of the search. When a change moves the schedules
/// and the control is no longer caught (`scripts/neg_control.sh` says so), run the control's command with the fault, take the "failing seed" lines from its output
/// and put them here.
fn known_schedules(f: impl Fn() + Send + Sync + 'static, seeds: &[u64]) {
    let f = Arc::new(f);
    for &seed in seeds {
        let f = f.clone();
        shuttle::check_random_with_seed(move || f(), seed, 1);
    }
}

#[test]
fn the_explicit_call_is_the_later_word() {
    let model = || {
        let rw = Arc::new(RouteWords::new(4).unwrap());
        let v = live(&rw, 1);
        // (the route sits on hart 1; the first wait comes from hart 2, the explicit call from hart 3)
        let aia = Arc::new(Mutex::new(1u16));
        let waiter = {
            let rw = rw.clone();
            thread::spawn(move || {
                rw.claim_place(v, 2);
            })
        };
        let w = {
            let (rw, aia) = (rw.clone(), aia.clone());
            thread::spawn(move || worker(&rw, &aia))
        };
        let d = {
            let (rw, aia) = (rw.clone(), aia.clone());
            thread::spawn(move || {
                rw.mark_placed(v);
                *aia.lock().unwrap() = 3;
            })
        };
        waiter.join().unwrap();
        w.join().unwrap();
        d.join().unwrap();
        // (the worker's last pass: a request the first pass did not see)
        worker(&rw, &aia);
        assert_eq!(
            *aia.lock().unwrap(),
            3,
            "the route ends where the explicit call put it"
        );
        assert!(rw.next_request().is_none(), "no request is left");
        assert_eq!(rw.unplaced(), 0);
        assert!(!rw.is_unplaced(v));
    };
    known_schedules(
        model,
        &[
            9347874648331244968,
            8532827627532560140,
            6983831446510653390,
        ],
    ); // (`fault-place-check-outside`)
    shuttle::check_random(model, 5000);
}

#[test]
fn the_count_of_unplaced_routes_is_exact() {
    shuttle::check_random(
        || {
            let rw = Arc::new(RouteWords::new(4).unwrap());
            let v1 = live(&rw, 1);
            let v2 = VectorRef { n: N, gen: 2 };
            let aia = Arc::new(Mutex::new(()));
            // (the writer: the route ends, and the slot is regranted with a new generation, under `AIA`)
            let writer = {
                let (rw, aia) = (rw.clone(), aia.clone());
                thread::spawn(move || {
                    let _g = aia.lock().unwrap();
                    rw.clear_place(v1);
                    rw.write_for_models(N as usize, None);
                    drop(_g);
                    thread::yield_now();
                    let _g = aia.lock().unwrap();
                    rw.write_for_models(N as usize, Some((2, FILE)));
                    rw.set_unplaced(v2);
                })
            };
            let waiter = {
                let rw = rw.clone();
                thread::spawn(move || {
                    // (a first wait on the old route, and one on the new)
                    rw.claim_place(v1, 2);
                    thread::yield_now();
                    rw.claim_place(v2, 2);
                })
            };
            let failing = {
                let (rw, aia) = (rw.clone(), aia.clone());
                thread::spawn(move || {
                    // (the worker's placements fail: asked again)
                    for _ in 0..3 {
                        while let Some((v, _)) = rw.next_request() {
                            let _g = aia.lock().unwrap();
                            rw.unplace(v);
                        }
                        thread::yield_now();
                    }
                })
            };
            writer.join().unwrap();
            waiter.join().unwrap();
            failing.join().unwrap();
            let want = [v1, v2].iter().filter(|v| rw.is_unplaced(**v)).count() as u64;
            assert_eq!(
                rw.unplaced(),
                want,
                "the count of unplaced routes is the routes whose word says unplaced"
            );
        },
        5000,
    );
}
