//! MLK1 (OD315 (1)): the frame database's records under the concurrency checkers. Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test frame_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test frame_concurrency
//! (`make os-models-loom` and `make os-models-shuttle-runs` run them, and the negative control `fault-frame-plain-store` under each). Without either cfg
//! this file is empty. The sequential model (a map from frame to count) is `frame_model.rs`.
//!
//! The model is the kernel's: one record array, shared by a view of the database for each hart (`FrameDb::view`), over one leaf allocator behind its own
//! lock (`PALLOC`, a mutex here). **No lock covers a record** (`FRAME` is gone from the hot paths): every change is a compare-and-swap.
//! Checked, with the harts racing on one frame: M1 (the count of a frame is the number of its holders, a pin counting as one: no frame is freed while
//! a holder has it, none is freed twice, none is leaked), M3 (a pin holds its reference: `pins <= refs`, so a frame a pin holds is not freed under it),
//! and at the end the leaf has every frame back and the database's two-layer audit passes.
#![cfg(any(loom, shuttle))]

use kcore::frame::{FrameDb, FrameSource, Pfn, Record};
use kcore::palloc::{Class, Palloc};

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

/// The kernel's `KernelLeaf`: every call one take of the leaf's lock.
struct Leaf(Arc<Mutex<Palloc>>);

impl FrameSource for Leaf {
    fn alloc(&mut self, order: usize) -> Option<Pfn> {
        self.0.lock().unwrap().alloc(order, Class::R)
    }
    fn alloc_contiguous(&mut self, n: usize) -> Option<Pfn> {
        self.0.lock().unwrap().alloc_contiguous(n, Class::R)
    }
    fn free(&mut self, pfn: Pfn, order: usize) {
        self.0.lock().unwrap().free(pfn, order);
    }
    fn total(&self) -> usize {
        self.0.lock().unwrap().total()
    }
    fn free_count(&self) -> usize {
        self.0.lock().unwrap().free_count()
    }
    fn has_order(&self, order: usize) -> bool {
        self.0.lock().unwrap().has_order(order)
    }
    fn audit(&self, held: &dyn Fn(Pfn) -> bool) -> Result<(), kcore::buddy::AuditError> {
        self.0.lock().unwrap().audit(held)
    }
}

/// A database of `total` frames and a view of it for each of `views` harts, all over one leaf.
fn world(total: usize, views: usize) -> Vec<FrameDb> {
    let leaf = Arc::new(Mutex::new(Palloc::new(0, total)));
    let records: &'static [Record] = Box::leak((0..total).map(|_| Record::new()).collect());
    let ranges = [(0u64, total)];
    let first = FrameDb::over(&ranges, records, Box::new(Leaf(leaf.clone()))).unwrap();
    let mut dbs: Vec<FrameDb> = (0..views)
        .map(|_| first.view(Box::new(Leaf(leaf.clone()))).unwrap())
        .collect();
    dbs.push(first);
    dbs
}

/// The end of every scenario: nothing is held, the leaf has every frame, the audit passes.
fn at_rest(db: &FrameDb, total: usize) {
    assert_eq!(db.free_count(), total, "a frame was leaked or lost");
    for f in 0..total as u64 {
        assert_eq!(db.refs(f), None, "frame {f} still counted");
        assert_eq!(db.pins(f), None, "frame {f} still pinned");
    }
    db.audit().unwrap();
}

/// Two harts drop the last two references of one frame at once: exactly one of them frees it, and it is freed once.
fn last_two_drops() {
    let mut dbs = world(1, 2);
    let mut main = dbs.pop().unwrap();
    let f = main.alloc().unwrap();
    main.inc(f).unwrap();
    let (mut a, mut b) = (dbs.pop().unwrap(), dbs.pop().unwrap());
    let t = thread::spawn(move || a.dec(f).unwrap());
    let u = thread::spawn(move || b.dec(f).unwrap());
    let freed = [t.join().unwrap(), u.join().unwrap()];
    assert_eq!(
        freed.iter().filter(|&&x| x).count(),
        1,
        "the last reference went twice or not at all: {freed:?}"
    );
    at_rest(&main, 1);
}

/// A holder pins the frame while another drops its reference and the pinner drops its own: the pin holds the frame until it is dropped, and the one
/// free is the last of the three drops.
fn pin_against_drops() {
    let mut dbs = world(1, 2);
    let mut main = dbs.pop().unwrap();
    let f = main.alloc().unwrap();
    main.inc(f).unwrap(); // (two holders: A and B)
    let (mut a, mut b) = (dbs.pop().unwrap(), dbs.pop().unwrap());
    let t = thread::spawn(move || a.dec(f).unwrap()); // (A lets go)
    let u = thread::spawn(move || {
        // (B pins, lets go of its own reference, and drops the pin: the frame stays until the last of the three)
        b.pin(f).unwrap();
        let first = b.dec(f).unwrap();
        assert!(!first, "the frame was freed under a pin");
        b.unpin(f).unwrap()
    });
    let freed = [t.join().unwrap(), u.join().unwrap()];
    assert_eq!(
        freed.iter().filter(|&&x| x).count(),
        1,
        "the frame was freed twice or not at all: {freed:?}"
    );
    at_rest(&main, 1);
}

/// Two harts pin and unpin the one frame a third holder keeps: the pin count is exact and the frame is never freed meanwhile; the holder frees it.
fn pins_against_pins() {
    let mut dbs = world(1, 2);
    let mut main = dbs.pop().unwrap();
    let f = main.alloc().unwrap();
    let (mut a, mut b) = (dbs.pop().unwrap(), dbs.pop().unwrap());
    let t = thread::spawn(move || {
        a.pin(f).unwrap();
        a.unpin(f).unwrap()
    });
    let u = thread::spawn(move || {
        b.pin(f).unwrap();
        b.unpin(f).unwrap()
    });
    assert!(
        !t.join().unwrap() && !u.join().unwrap(),
        "a pin let the holder's frame go"
    );
    assert_eq!(main.pins(f), Some(0), "the pins do not balance");
    assert_eq!(main.refs(f), Some(1));
    assert_eq!(main.dec(f), Ok(true));
    at_rest(&main, 1);
}

/// Two harts allocate while a third drops: no frame is handed to two holders, and when everything is given back the leaf has every frame.
fn alloc_against_drop() {
    let mut dbs = world(2, 2);
    let mut main = dbs.pop().unwrap();
    let kept = main.alloc().unwrap();
    let (mut a, mut b) = (dbs.pop().unwrap(), dbs.pop().unwrap());
    let t = thread::spawn(move || {
        let f = a.alloc();
        if let Some(f) = f {
            assert_eq!(a.refs(f), Some(1), "a fresh frame had other holders");
            assert_eq!(a.dec(f), Ok(true));
        }
        f
    });
    let u = thread::spawn(move || b.dec(kept).unwrap());
    let got = t.join().unwrap();
    assert!(u.join().unwrap(), "the frame's one holder did not free it");
    // (the other frame was free throughout: the allocator found it, whichever frame it handed out)
    assert!(
        got.is_some(),
        "a frame was free and the allocation was refused"
    );
    at_rest(&main, 2);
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

#[cfg(loom)]
fn check(f: fn(), seeds: &[u64]) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(f);
    let _ = seeds;
}

#[cfg(shuttle)]
fn check(f: fn(), seeds: &[u64]) {
    known_schedules(f, seeds);
    shuttle::check_random(f, 2000);
}

#[test]
fn the_last_two_drops_free_the_frame_once() {
    check(last_two_drops, &[]);
}

#[test]
fn a_pin_holds_the_frame_against_the_drops() {
    check(pin_against_drops, &[]);
}

#[test]
fn pins_balance_under_two_harts() {
    check(
        pins_against_pins,
        &[17955032310423884995, 8454249496112809654],
    ); // (`fault-frame-plain-store`)
}

#[test]
fn allocation_against_a_drop_hands_out_no_frame_twice() {
    check(alloc_against_drop, &[]);
}
