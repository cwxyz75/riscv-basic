//! STR7: the level NO_HOLDERS of a file's maker, settled under two locks (the maker's `OBJ`, then the family's `VMO` inside it), under loom and shuttle. The rules are
//! `kcore::holders::settle`'s and the notes' (`Vmos::file_note`): whoever drops the count to 0 posts a note (the memory worker settles it, later, from the count read under `OBJ`);
//! whoever raises it from 0 (`vmo_create_view`) settles itself after its own section.
//!
//! One file with a holder outside its maker (count 1, the level down). The **closer** ends it (count 0, one note); the **creator** makes a view (0 to 1, settles); the **worker**
//! runs the note after the closer is done, while the creator may be anywhere. Checked at the end of every run: the level is up exactly when the count is 0.
//! Negative control (must FAIL): `--features fault-holders-no-recheck`, a note's settle that raises the level without reading the count, which leaves it up over the view the
//! creator made when the worker runs after the creator's settle.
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
