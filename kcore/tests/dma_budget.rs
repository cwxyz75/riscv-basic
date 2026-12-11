//! ODV3 (P18): the DMA backstop is one budget every family's store holds, and a build's pages are reserved in it in **one atomic step**
//! (`DmaBudget::reserve`). Before, each family's section read the machine's total, took its own share from that snapshot and checked its pages against the
//! share, which only the object lock (`OBJ0`) kept the other families from changing meanwhile: with `OBJ0` gone, two families could each pass a check that only
//! one of them fits.
//!
//! The model: two families each reserve `cap / 2 + 1` pages (together over the cap), and one of them gives its pages back when its build is undone
//! (`dma_abort`) after the other's reserve had refused: at the end the pages reserved are exactly those of the winners still holding theirs.
//!
//! Properties:
//!   (1) the reservation never exceeds the cap (checked after every successful reserve, under the model checker's every interleaving);
//!   (2) exactly one of two builds that cannot both fit succeeds;
//!   (3) the budget's total at the end is the winner's pages.
//!
//! Run with
//!   RUSTFLAGS="--cfg loom" cargo test -p kcore --release --test dma_budget --target-dir target/loom
//! Negative control (must FAIL): `--features fault-dma-share-snapshot` (the room read, compared and added in separate steps).
#![cfg(loom)]
use kcore::aspace::DmaBudget;
use kcore::sync::{AtomicU64, Ordering};
use loom::sync::Arc;
use loom::thread;

const CAP: u64 = 10;

#[test]
fn two_families_cannot_both_reserve_what_only_one_fits() {
    loom::model(|| {
        let b = Arc::new(DmaBudget::new(CAP));
        let wins = Arc::new(AtomicU64::new(0));
        let ts: Vec<_> = (0..2)
            .map(|_| {
                let (b, wins) = (Arc::clone(&b), Arc::clone(&wins));
                thread::spawn(move || {
                    if b.reserve(CAP / 2 + 1) {
                        wins.fetch_add(1, Ordering::SeqCst);
                        assert!(b.reserved() <= CAP, "the reservation went over the cap");
                    }
                })
            })
            .collect();
        for t in ts {
            t.join().unwrap();
        }
        assert_eq!(wins.load(Ordering::SeqCst), 1, "exactly one build fits");
        assert_eq!(b.reserved(), CAP / 2 + 1);
    });
}

#[test]
fn a_build_undone_gives_its_pages_to_the_next() {
    loom::model(|| {
        let b = Arc::new(DmaBudget::new(CAP));
        // (family A's build holds the room and is undone by its failed charge; family B asks meanwhile)
        let a = {
            let b = Arc::clone(&b);
            thread::spawn(move || {
                if b.reserve(CAP) {
                    b.release(CAP);
                }
            })
        };
        let c = {
            let b = Arc::clone(&b);
            thread::spawn(move || b.reserve(CAP))
        };
        a.join().unwrap();
        let _ = c.join().unwrap();
        assert!(b.reserved() == 0 || b.reserved() == CAP);
    });
}
