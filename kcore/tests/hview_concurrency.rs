//! The published copy of a handle table under the model checkers (OSP3, OD276, OD319): a lookup takes no lock, a close and an insert run on another hart.
//!
//! * `cell_*` drive one [`Cell`] (the sequence-lock protocol) directly, under loom (every ordering the memory model allows) and shuttle;
//! * `table_*` drive a real `HandleTable` with its directory, a writer under a lock against readers that use only the directory (`lookup_in`), under shuttle:
//!   a close racing a lookup never yields an object that was not the handle's own, and never more rights than the handle had.
//!
//! What must hold in every interleaving: a reader's answer for a handle is BAD_HANDLE or **exactly** the entry that handle was made with (the object of the
//! handle's own occupancy and its rights, never the words of another occupancy of the slot), and a handle that was seen closed never comes back.
//!
//! Negative controls (features of `kcore`, each must make a test here fail): `fault-hview-no-recheck` (a reader that does not look at the version again),
//! `fault-hview-publish-first` (the version is stored occupied before the words), `fault-hview-no-fence` (loom only: shuttle's memory is sequentially
//! consistent), `fault-insert-no-shade` is for `sweep_slices`.
//!
//! Run with
//!   RUSTFLAGS="--cfg loom"    cargo test -p kcore --release --test hview_concurrency --target-dir target/loom
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test hview_concurrency --target-dir target/shuttle
#![cfg(any(loom, shuttle))]

use abi::rights::Rights;
use kcore::handle::Entry;
use kcore::hview::Cell;
use kcore::object::ObjId;
#[cfg(shuttle)]
use kcore::{
    handle::{Growth, HandleTable},
    hview::{lookup_in, FixedDir},
    ipc::{event_create, Kobjs},
};

#[cfg(loom)]
use loom::{sync::Arc, thread};
#[cfg(shuttle)]
use shuttle::{sync::Arc, sync::Mutex, thread};

fn entry(index: u64, rights: u32) -> Entry {
    Entry {
        obj: ObjId::from_words([index, 0]).unwrap(),
        rights: Rights(rights),
    }
}

/// One cell, reused: occupied at generation 0, freed, occupied at generation 1 with other words (the writer), against a reader that looks at the newer
/// generation and then the older (the model's state space is small on purpose: loom visits every ordering the memory model allows).
fn cell_reuse_is_never_torn() {
    let cell = Arc::new(Cell::new());
    let (a, b) = (entry(1, 0x11), entry(2, 0x22));
    let r = {
        let cell = cell.clone();
        thread::spawn(move || {
            // (the newer generation first: once it has been seen, the older never comes back)
            let new = cell.read(1);
            let old = cell.read(0);
            if let Ok(e) = new {
                assert_eq!(e, b, "generation 1 read as another occupancy's words");
                assert!(old.is_err(), "a handle seen closed came back");
            }
            if let Ok(e) = old {
                assert_eq!(e, a, "generation 0 read as another occupancy's words");
            }
        })
    };
    cell.set(0, a);
    cell.clear(1);
    cell.set(1, b);
    r.join().unwrap();
    assert!(cell.read(0).is_err());
    assert_eq!(cell.read(1), Ok(b));
}

#[cfg(loom)]
#[test]
fn loom_cell_reuse_is_never_torn() {
    loom::model(cell_reuse_is_never_torn);
}

/// T346 (OD160): schedules known to show a planted fault, run before the random search so that the fault's negative control is caught on every run,
/// not on most (a random search alone missed `fault-cpu-alarm-no-retry` and `fault-takeout-no-shade` about one run in thirty). Each seed is one
/// schedule of shuttle's random scheduler: the one it prints as "failing seed" when a run catches the fault, replayed with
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

#[cfg(shuttle)]
#[test]
fn shuttle_cell_reuse_is_never_torn() {
    // (`fault-hview-no-recheck`, then `fault-hview-publish-first`)
    known_schedules(
        cell_reuse_is_never_torn,
        &[
            10521059259313907360,
            10741014770497867265,
            10274175043372128588,
            15460930112426244588,
        ],
    );
    shuttle::check_random(cell_reuse_is_never_torn, 5000);
}

/// A table with a directory the readers share, and the writer's side of it.
#[cfg(shuttle)]
struct Writer {
    reg: kcore::ipc::KOwned,
    table: HandleTable,
}

#[cfg(shuttle)]
fn setup() -> (Arc<FixedDir>, Writer) {
    let dir = Arc::new(FixedDir::new(4));
    let table = HandleTable::with_dir(8, Arc::new(Growth::new()), dir.clone());
    (
        dir,
        Writer {
            reg: kcore::ipc::KOwned::new(),
            table,
        },
    )
}

/// The scenario's writer: an event, a duplicate of it with fewer rights, the original closed, a second event in the slot the first left.
/// Returns the handles it made and what each was made with, as the table itself reports them.
#[cfg(shuttle)]
fn scenario(w: &mut Writer) -> [(abi::Handle, Entry); 3] {
    let a = event_create(&mut w.reg.cx(), &mut w.table).unwrap();
    let ea = w.table.get(a).unwrap();
    let d = w
        .table
        .duplicate(&mut w.reg.cx(), a, Rights::SIGNAL)
        .unwrap();
    let ed = w.table.get(d).unwrap();
    w.table.close(&mut w.reg.cx(), a).unwrap();
    let b = event_create(&mut w.reg.cx(), &mut w.table).unwrap();
    let eb = w.table.get(b).unwrap();
    [(a, ea), (d, ed), (b, eb)]
}

/// A close racing lookups: for every handle the scenario made, a lookup returns BAD_HANDLE or the entry that handle was made with (the object of its own
/// occupancy, the rights it had: never the rights of its duplicate or of the event that reused its slot); the duplicate, never closed, is found once the
/// writer has made it; a closed handle seen closed does not come back.
#[cfg(shuttle)]
fn table_close_racing_lookup() {
    // (the handles and entries the scenario makes, learned from one run on a table of the same shape: the registry and the table are deterministic)
    let (_, mut probe) = setup();
    let expect = scenario(&mut probe);
    let (dir, writer) = setup();
    let writer = Arc::new(Mutex::new(writer));
    let w = {
        let writer = writer.clone();
        thread::spawn(move || {
            let mut g = writer.lock().unwrap();
            let got = scenario(&mut g);
            assert_eq!(got, expect, "the scenario is deterministic");
        })
    };
    let readers: Vec<_> = (0..2)
        .map(|k| {
            let dir = dir.clone();
            thread::spawn(move || {
                let [(a, ea), (d, ed), (b, eb)] = expect;
                // (the newest first, so that what is seen of the later events bounds what may be seen of the earlier: b is made after a is closed)
                let rb = lookup_in(&*dir, b);
                let rd = lookup_in(&*dir, d);
                let ra = lookup_in(&*dir, a);
                if let Ok(e) = rb {
                    assert_eq!(
                        e, eb,
                        "reader {k}: the reused slot read as another occupancy"
                    );
                    assert!(
                        ra.is_err(),
                        "reader {k}: a closed handle came back after its slot's next"
                    );
                }
                if let Ok(e) = rd {
                    assert_eq!(e, ed, "reader {k}: the duplicate read with other rights");
                    assert!(
                        !e.rights.contains(Rights::DUPLICATE)
                            || ed.rights.contains(Rights::DUPLICATE),
                        "reader {k}: more rights than the handle had"
                    );
                }
                if let Ok(e) = ra {
                    assert_eq!(
                        e, ea,
                        "reader {k}: the closed handle read as another occupancy"
                    );
                }
            })
        })
        .collect();
    w.join().unwrap();
    for r in readers {
        r.join().unwrap();
    }
    // (afterwards: the closed handle is gone, the others are there)
    let [(a, _), (d, ed), (b, eb)] = expect;
    assert!(lookup_in(&*dir, a).is_err());
    assert_eq!(lookup_in(&*dir, d), Ok(ed));
    assert_eq!(lookup_in(&*dir, b), Ok(eb));
}

#[cfg(shuttle)]
#[test]
fn shuttle_table_close_racing_lookup() {
    shuttle::check_random(table_close_racing_lookup, 5000);
}

/// The table, as a lookup finds it with no race, agrees with the cells (the writer's own reads and the readers' through the directory): the plain
/// single-thread check that the table publishes every change (insert, close, duplicate, replace).
#[cfg(shuttle)]
#[test]
fn table_and_cells_agree_without_a_race() {
    // (the cells' atomics are shuttle's: they run inside one of its executions, of one thread)
    shuttle::check_random(table_and_cells_agree, 1);
}

#[cfg(shuttle)]
fn table_and_cells_agree() {
    let (dir, mut w) = setup();
    let [(a, _), (d, ed), (b, eb)] = scenario(&mut w);
    assert!(lookup_in(&*dir, a).is_err());
    assert_eq!(lookup_in(&*dir, d), Ok(ed));
    assert_eq!(lookup_in(&*dir, b), Ok(eb));
    let r = w.table.replace(&mut w.reg.cx(), d, Rights::NONE).unwrap();
    assert!(lookup_in(&*dir, d).is_err());
    assert_eq!(lookup_in(&*dir, r), w.table.get(r));
}
