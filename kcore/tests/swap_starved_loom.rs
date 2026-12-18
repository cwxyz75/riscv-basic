//! AVR6 (OD417, PG2): the entry to the starved state and the answer to a write, under loom and shuttle: a swap read that found no frame is never left with its event
//! past. The functions run are `kcore::starved`'s (`starve`, `write_ended`, `marked`: the kernel runs the same over `core`'s atomics, `kcore::swap::starve` and
//! `ksys::swap::swap_answer`), here over the checker's.
//!
//! One read has found no frame; one write is in flight, whose frame is the only one there is.
//!
//! * **The entry** (a flush under the area's `OBJ`, the lock a `Mutex` here): the mark, **then** the count of writes in flight. Nonzero: stop, the answer will flush (S4).
//!   Zero: one more try for a frame (the write answered before the load freed its frame before it lowered the count); a try that finds none is NO_MEMORY (S5), which
//!   needs somebody to have taken the frame (a stranger).
//! * **The answer**: the frame is freed, **then** the count goes down, **then** the marks are loaded and the marked area is flushed (a try for a frame; one that finds
//!   none is a new entry, which with nothing in flight queues the memory worker's unit).
//!
//! In every schedule the read ends in one of: it began (it has the frame), it was ended NO_MEMORY **and a stranger took the frame**, or an event is pending that will
//! decide it: a write in flight, or the unit queued. Never "stopped, and nobody will flush".
//!
//! Negative control (must FAIL under loom and shuttle): `--features fault-starved-count-first`, `starve` loads the count before it sets the mark.
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test swap_starved_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test swap_starved_loom --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::starved;
use kcore::sync::{AtomicU32, AtomicU64};
use std::sync::Arc;

#[cfg(loom)]
use loom::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
};
#[cfg(shuttle)]
use shuttle::{
    sync::{
        atomic::{AtomicBool, Ordering},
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

/// How the starved read ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fate {
    Waiting,
    Began,
    NoMemory,
}

struct World {
    /// The area's pager's `OBJ`.
    obj: Mutex<Fate>,
    mark: AtomicU32,
    writes: AtomicU64,
    /// The frames free: the answer's write frees one (a read-modify-write, as the frame allocator's lock is: loom's plain store and swap on one word are not ordered
    /// in its modification order, so a model of an allocator is made of read-modify-writes).
    frame: AtomicU64,
    /// A stranger took it.
    stolen: AtomicBool,
    /// The memory worker's unit was queued.
    unit: AtomicBool,
    /// The answer flushed the area (it saw the mark).
    flushed: AtomicBool,
}

impl World {
    fn new(strangers: bool) -> Arc<World> {
        let w = Arc::new(World {
            obj: Mutex::new(Fate::Waiting),
            mark: AtomicU32::new(0),
            writes: AtomicU64::new(0),
            frame: AtomicU64::new(0),
            stolen: AtomicBool::new(false),
            unit: AtomicBool::new(false),
            flushed: AtomicBool::new(false),
        });
        // the write in flight (counted when it began)
        starved::write_began(&w.writes);
        let _ = strangers;
        w
    }

    /// A try for a frame: the one there is, if it is free.
    fn take_frame(&self) -> bool {
        let mut n = self.frame.load(Ordering::SeqCst);
        while n > 0 {
            match self
                .frame
                .compare_exchange(n, n - 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(now) => n = now,
            }
        }
        false
    }

    /// One flush of the area as a finder that is no waiter: the read's begin, or the entry again.
    fn flush(&self, g: &mut Fate) -> Option<u64> {
        if *g != Fate::Waiting {
            return None;
        }
        if self.take_frame() {
            *g = Fate::Began;
            return None;
        }
        Some(starved::starve(&self.mark, &self.writes, 0))
    }
}

fn model(strangers: bool) {
    let w = World::new(strangers);
    // the waiter's flush (the entry): the begin found no frame; the mark and the count in one hold, the decision after it
    let entry = {
        let w = w.clone();
        thread::spawn(move || {
            let n = {
                let mut g = w.obj.lock().unwrap();
                // (the begin's try, which found no frame, was before the hold's mark)
                if w.take_frame() {
                    *g = Fate::Began;
                    return;
                }
                starved::starve(&w.mark, &w.writes, 3)
            };
            if n > 0 {
                return; // S4: the answer's flush will begin it
            }
            // nothing in flight: one more try, then S5
            let mut g = w.obj.lock().unwrap();
            if *g == Fate::Waiting {
                if w.take_frame() {
                    *g = Fate::Began;
                } else {
                    *g = Fate::NoMemory;
                }
            }
        })
    };
    // the answer to the write: the frame is freed, the count goes down, the marks are loaded, each marked area is flushed
    let answer = {
        let w = w.clone();
        thread::spawn(move || {
            w.frame.fetch_add(1, Ordering::SeqCst);
            starved::write_ended(&w.writes);
            let mut marked = false;
            starved::marked(std::slice::from_ref(&w.mark), &mut |_| marked = true);
            if marked {
                w.flushed.store(true, Ordering::SeqCst);
                let mut g = w.obj.lock().unwrap();
                if let Some(n) = w.flush(&mut g) {
                    // a new entry (a stranger took the frame): with nothing in flight the memory worker's unit is queued
                    if n == 0 {
                        w.unit.store(true, Ordering::SeqCst);
                    }
                }
            }
        })
    };
    let stranger = strangers.then(|| {
        let w = w.clone();
        thread::spawn(move || {
            if w.take_frame() {
                w.stolen.store(true, Ordering::SeqCst);
            }
        })
    });
    entry.join().unwrap();
    answer.join().unwrap();
    if let Some(s) = stranger {
        s.join().unwrap();
    }
    let fate = *w.obj.lock().unwrap();
    let pending = w.writes.load_sc_for_test() > 0 || w.unit.load(Ordering::SeqCst);
    match fate {
        Fate::Began => {}
        Fate::NoMemory => assert!(
            w.stolen.load(Ordering::SeqCst),
            "ended NO_MEMORY with a frame that nobody took: a spurious refusal"
        ),
        Fate::Waiting => assert!(
            pending,
            "the read was left starved with no write in flight and no unit queued: a lost wake (flushed: {}, mark {}, stolen {})",
            w.flushed.load(Ordering::SeqCst),
            starved::best(std::slice::from_ref(&w.mark)).is_some(),
            w.stolen.load(Ordering::SeqCst)
        ),
    }
}

trait LoadForTest {
    fn load_sc_for_test(&self) -> u64;
}

impl LoadForTest for AtomicU64 {
    fn load_sc_for_test(&self) -> u64 {
        starved::in_flight(self)
    }
}

#[test]
fn a_read_that_found_no_frame_is_never_left_with_its_event_past() {
    explore(|| model(false));
}

#[test]
fn and_with_a_stranger_taking_the_frame() {
    explore(|| model(true));
}
