//! ODV2: the identities' words are read with no lock while one writer (the route table, under `AIA`) makes the transitions of an identity's life: allocated (Opening),
//! opened (Live), moved to another hart (the old one Moved, then Retiring when the new one opens), retired (Free), ended (Retiring) and retired again. Two readers
//! poll both identities' words with no lock; **each value a reader sees is a state the writer's history has, and the states one reader sees go forward in that
//! history** (never a free identity in the middle of a life, never a state back). The history is made by running the same life once on a table of its own.
//!
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test msiid_words_concurrency --target-dir target/shuttle
//! Negative control (must FAIL): `--features fault-idword-transient-free` (the word freed before it is written: a reader sees Free in the middle of a transition).
#![cfg(shuttle)]
use kcore::msiid::{MsiIds, Place, Route, Slot};
use shuttle::sync::Arc;
use shuttle::thread;

/// The two identities of the life: the first on hart 0, the one it moves to on hart 1.
fn life(ids: &mut MsiIds, step: &mut dyn FnMut(&MsiIds)) -> [Place; 2] {
    let a = Place {
        hart: 0,
        id: ids.alloc(0, Route::Wired(5)).unwrap(),
    };
    step(ids);
    ids.opened(a).unwrap();
    step(ids);
    let b = Place {
        hart: 1,
        id: ids.move_to(a, 1).unwrap(),
    };
    step(ids);
    ids.opened(b).unwrap();
    step(ids);
    ids.retired(a).unwrap();
    step(ids);
    ids.end(b).unwrap();
    step(ids);
    ids.retired(b).unwrap();
    step(ids);
    [a, b]
}

/// The life run once on a table of its own: the identities it uses and the states each has, in order.
fn history() -> ([Place; 2], [Vec<Option<Slot>>; 2]) {
    let mut ids = MsiIds::new(2, 7).unwrap();
    let mut seen: Vec<Place> = Vec::new();
    let _ = life(&mut ids, &mut |ids| {
        for hart in 0..2u16 {
            for id in 2..=7u16 {
                let p = Place { hart, id };
                if ids.slot(p) != Some(Slot::Free) && !seen.contains(&p) {
                    seen.push(p);
                }
            }
        }
    });
    assert_eq!(seen.len(), 2);
    let places = [seen[0], seen[1]];
    let mut ids = MsiIds::new(2, 7).unwrap();
    let mut hist: [Vec<Option<Slot>>; 2] = [vec![Some(Slot::Free)], vec![Some(Slot::Free)]];
    let _ = life(&mut ids, &mut |ids| {
        for (i, p) in places.iter().enumerate() {
            let s = ids.slot(*p);
            if hist[i].last() != Some(&s) {
                hist[i].push(s);
            }
        }
    });
    (places, hist)
}

#[test]
fn a_reader_sees_the_writers_history_forward() {
    shuttle::check_random(
        || {
            let (places, hist) = history();
            let hist = Arc::new(hist);
            let mut ids = MsiIds::new(2, 7).unwrap();
            let words = ids.words();
            let writer = thread::spawn(move || {
                let _ = life(&mut ids, &mut |_| thread::yield_now());
            });
            let readers: Vec<_> = (0..2)
                .map(|_| {
                    let (words, hist) = (words.clone(), hist.clone());
                    thread::spawn(move || {
                        let mut at = [0usize; 2];
                        for _ in 0..24 {
                            for (i, p) in places.iter().enumerate() {
                                let s = words.slot(*p);
                                let Some(k) = hist[i][at[i]..].iter().position(|h| *h == s) else {
                                    panic!(
                                        "{p:?}: a reader saw {s:?}, which is not a state of the writer's history from {:?} on ({:?})",
                                        hist[i].get(at[i]),
                                        hist[i]
                                    );
                                };
                                at[i] += k;
                            }
                            thread::yield_now();
                        }
                    })
                })
                .collect();
            writer.join().unwrap();
            for r in readers {
                r.join().unwrap();
            }
        },
        3000,
    );
}
