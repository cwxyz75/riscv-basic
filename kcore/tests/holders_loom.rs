//! STR7: the level NO_HOLDERS of a file's maker, settled under two locks (the maker's `OBJ`, then the family's `VMO` inside it), under loom and shuttle. The rules are
//! `kcore::holders::settle`'s and the notes' (`Vmos::file_note`): whoever drops the count to 0 posts a note (the memory worker settles it, later, from the count read under `OBJ`);
//! whoever raises it from 0 (`vmo_create_view`) settles itself after its own section.
//!
//! One file with a holder outside its maker (count 1, the level down). The **closer** ends it (count 0, one note); the **creator** makes a view (0 to 1, settles); the **worker**
//! runs the note after the closer is done, while the creator may be anywhere. Checked at the end of every run: the level is up exactly when the count is 0.
//! Negative control (must FAIL): `--features fault-holders-no-recheck`, a note's settle that raises the level without reading the count, which leaves it up over the view the
//! creator made when the worker runs after the creator's settle.
//!
//! The second scenario (`run_derived`) is the review's: the one view's holder is closed while a holder derived from it (a mapping made through the view: `process_map`, REPLACE, a clone)
//! is being added, and the note's `pending` bit is modelled (a note is posted only when none is queued; the worker clears it when it takes the note). The derived add reads the count in the
//! section that adds it and is refused at 0 (the view's close came first: BAD_HANDLE); it never raises the count from 0, so it never needs a settle. Negative control (must FAIL):
//! `--features fault-holders-derived-unchecked`, an add that does not look at the count, which leaves the level up over a mapping that holds the file.
//!
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test holders_loom --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test holders_loom --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use kcore::holders::settle;
use kcore::ipc::vmo_obj;
use std::sync::Arc;

#[cfg(loom)]
use loom::{sync::Mutex, thread};
#[cfg(shuttle)]
use shuttle::{sync::Mutex, thread};

/// The maker's object (its flags, under its `OBJ`) and the file's count (under the family's lock).
struct World {
    obj: Mutex<u8>,
    family: Mutex<u32>,
}

/// A settle as the kernel makes it: under `OBJ`, the family's section opened inside the take.
fn settled(w: &World, from_note: bool) {
    let mut fl = w.obj.lock().unwrap();
    settle(
        &mut fl,
        || {
            let n = *w.family.lock().unwrap();
            Some(n)
        },
        from_note,
    );
}

fn run() {
    let w = Arc::new(World {
        obj: Mutex::new(vmo_obj::SERVER),
        family: Mutex::new(1),
    });
    let closer = {
        let w = w.clone();
        thread::spawn(move || {
            // (`file_out_drop`: the count falls in the family's section, and the note is posted if it reached 0)
            let mut n = w.family.lock().unwrap();
            *n -= 1;
            *n == 0
        })
    };
    let creator = {
        let w = w.clone();
        thread::spawn(move || {
            let was_zero = {
                let mut n = w.family.lock().unwrap();
                *n += 1;
                *n == 1
            };
            // (`vmo_create_view`: the only call that raises the count from 0 settles itself, after its section)
            if was_zero {
                settled(&w, false);
            }
        })
    };
    let posted = closer.join().unwrap();
    if posted {
        // (the memory worker, some time after the closer's section)
        settled(&w, true);
    }
    creator.join().unwrap();
    let n = *w.family.lock().unwrap();
    let up = *w.obj.lock().unwrap() & vmo_obj::NO_HOLDERS != 0;
    assert_eq!(
        up,
        n == 0,
        "the level is up exactly when nothing outside holds the file (count {n})"
    );
}

#[cfg(loom)]
#[test]
fn the_last_close_racing_a_new_view_leaves_the_level_true_to_the_count() {
    loom::model(run);
}

#[cfg(shuttle)]
#[test]
fn the_last_close_racing_a_new_view_leaves_the_level_true_to_the_count() {
    shuttle::check_random(run, 5000);
}

/// The family's side of the second scenario: the count, and the note's bit and its queue (`Vmos::file_note`, `take_holders`).
struct Fam {
    outside: u32,
    pending: bool,
    notes: u32,
}

struct World2 {
    obj: Mutex<u8>,
    family: Mutex<Fam>,
}

/// `file_out_drop`: the count falls, and a note is posted if it reached 0 and none is queued.
fn drop_one(w: &World2) {
    let mut f = w.family.lock().unwrap();
    f.outside -= 1;
    if f.outside == 0 && !f.pending {
        f.pending = true;
        f.notes += 1;
    }
}

/// The memory worker's pass: the note's bit is cleared when it is taken, then the maker's level is settled from the count read under `OBJ`.
fn drain(w: &World2) {
    loop {
        {
            let mut f = w.family.lock().unwrap();
            if f.notes == 0 {
                return;
            }
            f.notes -= 1;
            f.pending = false;
        }
        let mut fl = w.obj.lock().unwrap();
        settle(
            &mut fl,
            || {
                let n = w.family.lock().unwrap().outside;
                Some(n)
            },
            true,
        );
    }
}

fn run_derived() {
    let w = Arc::new(World2 {
        obj: Mutex::new(vmo_obj::SERVER),
        family: Mutex::new(Fam {
            outside: 1,
            pending: false,
            notes: 0,
        }),
    });
    // (the view's last close)
    let closer = {
        let w = w.clone();
        thread::spawn(move || drop_one(&w))
    };
    // (a mapping through the view, resolved before the close: it adds in its own section, and is refused if the count is 0 by then; once made, it is closed again)
    let mapper = {
        let w = w.clone();
        thread::spawn(move || {
            let added = {
                let mut f = w.family.lock().unwrap();
                if f.outside == 0 && !cfg!(feature = "fault-holders-derived-unchecked") {
                    false
                } else {
                    f.outside += 1;
                    true
                }
            };
            added
        })
    };
    let worker = {
        let w = w.clone();
        thread::spawn(move || drain(&w))
    };
    closer.join().unwrap();
    let kept = mapper.join().unwrap();
    worker.join().unwrap();
    // (the worker, later: whatever note is still queued)
    drain(&w);
    let (n, pending) = {
        let f = w.family.lock().unwrap();
        (f.outside, f.pending)
    };
    assert!(!pending, "no note is left queued");
    assert_eq!(
        n,
        u32::from(kept),
        "the count is the mapping, if it was made"
    );
    let up = *w.obj.lock().unwrap() & vmo_obj::NO_HOLDERS != 0;
    assert_eq!(
        up,
        n == 0,
        "the level is up exactly when nothing outside holds the file (count {n})"
    );
    // (the mapping's own close, if it was made: the second last close posts again, since the first note was taken)
    if kept {
        drop_one(&w);
        drain(&w);
        let up = *w.obj.lock().unwrap() & vmo_obj::NO_HOLDERS != 0;
        assert!(
            up,
            "the mapping's close, the last one, is told to the maker"
        );
    }
}

#[cfg(loom)]
#[test]
fn a_mapping_racing_the_last_views_close_is_refused_or_keeps_the_level_down() {
    loom::model(run_derived);
}

#[cfg(shuttle)]
#[test]
fn a_mapping_racing_the_last_views_close_is_refused_or_keeps_the_level_down() {
    shuttle::check_random(run_derived, 5000);
}
