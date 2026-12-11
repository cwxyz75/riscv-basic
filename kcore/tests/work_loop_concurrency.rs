//! ODV2: the route work of a hart (`aia::route_work`) takes the identities its file's set names, with no scan. The writers (the route table under `AIA`, the real
//! `MsiIds`) store an identity's word and then mark it in its hart's set (`MsiIds::work`), then ask the hart (a flag); the hart clears its flag **first**, then takes
//! the set, then opens or retires what it finds. Checked: whatever the writer does and however the hart is scheduled, **once the writer has stopped and the hart's
//! last pass is made, no identity is left Opening or Retiring, and the set is empty** (an identity marked is always visited). The writer allocates and ends
//! identities on the hart's file, including ones it ends before the hart has opened them.
//!
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test work_loop_concurrency --target-dir target/shuttle
//! Negative control (must FAIL): `--features fault-work-take-before-flag` (the hart takes the set, then clears its flag: a mark made between the two has its flag
//! cleared and nobody comes for it).
#![cfg(shuttle)]
use kcore::msiid::{MsiIds, Place, Route, Slot};
use shuttle::sync::atomic::{AtomicBool, Ordering};
use shuttle::sync::{Arc, Mutex};
use shuttle::thread;

const HART: u16 = 1;

fn pass(
    words: &kcore::msiid::IdWords,
    work: &kcore::deferred::PendingSet,
    ids: &Mutex<MsiIds>,
    flag: &AtomicBool,
) {
    let handle = |i: usize| {
        let p = Place {
            hart: HART,
            id: u16::try_from(i).unwrap(),
        };
        match words.slot(p) {
            Some(Slot::Opening { .. }) => {
                let _ = ids.lock().unwrap().opened(p);
            }
            Some(Slot::Retiring { .. }) => {
                let _ = ids.lock().unwrap().retired(p);
            }
            _ => {}
        }
    };
    if cfg!(feature = "fault-work-take-before-flag") {
        let mut batch = Vec::new();
        while let Some(i) = work.take_from(0) {
            batch.push(i);
        }
        flag.swap(false, Ordering::AcqRel);
        batch.into_iter().for_each(handle);
        return;
    }
    if flag.swap(false, Ordering::AcqRel) {
        while let Some(i) = work.take_from(0) {
            handle(i);
        }
    }
}

#[test]
fn an_identity_marked_is_always_visited() {
    shuttle::check_random(
        || {
            let ids = MsiIds::new(2, 7).unwrap();
            let words = ids.words();
            let work = ids.work();
            let ids = Arc::new(Mutex::new(ids));
            let flag = Arc::new(AtomicBool::new(false));
            let done = Arc::new(AtomicBool::new(false));
            let writer = {
                let (ids, flag, done) = (ids.clone(), flag.clone(), done.clone());
                thread::spawn(move || {
                    let ask = || flag.store(true, Ordering::Release);
                    let a = ids.lock().unwrap().alloc(HART, Route::Wired(1)).unwrap();
                    ask();
                    let b = ids.lock().unwrap().alloc(HART, Route::Wired(2)).unwrap();
                    ask();
                    let pa = Place { hart: HART, id: a };
                    let pb = Place { hart: HART, id: b };
                    let _ = ids.lock().unwrap().end(pa);
                    ask();
                    let _ = ids.lock().unwrap().end(pb);
                    ask();
                    done.store(true, Ordering::Release);
                })
            };
            let hart = {
                let (words, work, ids, flag, done) = (
                    words.clone(),
                    work.clone(),
                    ids.clone(),
                    flag.clone(),
                    done.clone(),
                );
                thread::spawn(move || loop {
                    pass(&words, &work[usize::from(HART)], &ids, &flag);
                    if done.load(Ordering::Acquire) && !flag.load(Ordering::Acquire) {
                        // (the last pass: the writer is done, and every ask of it has been answered)
                        break;
                    }
                    thread::yield_now();
                })
            };
            writer.join().unwrap();
            hart.join().unwrap();
            for id in 2..=7u16 {
                let s = words.slot(Place { hart: HART, id });
                assert!(
                    matches!(s, Some(Slot::Free | Slot::Live { .. })),
                    "identity {id} was left {s:?}: marked and never visited"
                );
            }
            assert!(
                work[usize::from(HART)].take_from(0).is_none(),
                "the hart's set still holds an identity"
            );
        },
        5000,
    );
}
