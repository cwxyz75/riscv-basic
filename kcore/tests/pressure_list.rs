//! ORG2 (K18, P16): the memory-pressure objects are listed in the job tree ([`kcore::job::Jobs::pressure_add`]), not in a list of the registry's: made
//! under their payer's job (the root for an object charged to no one), unlisted by their destruction, walked a batch at a time by `sync_pressure_signals`
//! (the collector's walk), and an object made while the level has moved past what the objects show is made at the level the ledger is at now.
use abi::signals::{PRESSURE_CRITICAL, PRESSURE_NORMAL};
use kcore::handle::HandleTable;
use kcore::ipc::{self, Quota};
use kcore::job::{JobId, Jobs, Limits, Payer, PressureCursor};
use kcore::object::ObjId;
use kcore::pressure::{Level, PressureCell, Thresholds};

fn world() -> (kcore::ipc::KOwned, Jobs, &'static PressureCell) {
    let cell: &'static PressureCell = Box::leak(Box::new(PressureCell::new()));
    cell.set_thresholds(Thresholds::for_ram(1000));
    cell.note_frames(1000);
    let mut jobs = Jobs::new();
    jobs.set_pressure(cell);
    (kcore::ipc::KOwned::new(), jobs, cell)
}

/// Every object the walk finds, in the order it finds them.
fn listed(jobs: &Jobs) -> Vec<ObjId> {
    let mut cursor = PressureCursor::start();
    let mut all = Vec::new();
    loop {
        let mut batch = [ObjId::from_words([0, 0]).unwrap(); 5];
        let n = jobs.pressure_next(&mut cursor, &mut batch);
        if n == 0 && cursor.ended() {
            return all;
        }
        all.extend_from_slice(&batch[..n]);
    }
}

fn sig(reg: &kcore::ipc::KOwned, o: ObjId) -> u32 {
    ipc::signals_of_object(reg, o).unwrap()
}

#[test]
fn a_pressure_object_is_listed_under_its_payer_and_leaves_with_its_destruction() {
    let (mut reg, mut jobs, cell) = world();
    let mut t = HandleTable::new(64);
    let a = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let pa = jobs.admit(a, abi::deny::PRESSURE).unwrap();
    let mut made = Vec::new();
    for payer in [Some(pa), Some(pa), None] {
        let mut q = match payer {
            Some(p) => Quota::new(&mut jobs, p),
            None => Quota::uncharged(&mut jobs),
        };
        let h =
            ipc::pressure_object_create_in(&mut reg.cx(), &mut t, Level::Normal, &mut q).unwrap();
        made.push((h, t.get(h).unwrap().obj));
    }
    let mut want: Vec<ObjId> = made.iter().map(|m| m.1).collect();
    let mut got = listed(&jobs);
    want.sort();
    got.sort();
    assert_eq!(got, want, "every object is listed once");
    // the level moves and the walk brings every object to it
    cell.note_frames(0);
    assert_eq!(cell.level(), Level::Critical);
    ipc::sync_pressure_signals(&mut reg.cx(), &mut jobs, Level::Critical);
    for (_, o) in &made {
        assert_eq!(sig(&reg, *o) & PRESSURE_CRITICAL, PRESSURE_CRITICAL);
    }
    // a destroyed object leaves the list at once
    let (h, gone) = made[0];
    t.close(&mut reg.cx(), h).unwrap();
    drop(reg.cx().take_cleanups());
    assert!(!listed(&jobs).contains(&gone));
    assert_eq!(listed(&jobs).len(), 2);
}

#[test]
fn the_walk_takes_every_object_in_batches_across_jobs() {
    let (mut reg, mut jobs, cell) = world();
    let mut t = HandleTable::new(200);
    let mut all = Vec::new();
    for j in 0..3 {
        let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
        let p = jobs.admit(job, abi::deny::PRESSURE).unwrap();
        for _ in 0..(10 + 15 * j) {
            let mut q = Quota::new(&mut jobs, p);
            let h = ipc::pressure_object_create_in(&mut reg.cx(), &mut t, Level::Normal, &mut q)
                .unwrap();
            all.push(t.get(h).unwrap().obj);
        }
    }
    assert!(all.len() > 16 * 3);
    cell.note_frames(0);
    ipc::sync_pressure_signals(&mut reg.cx(), &mut jobs, Level::Critical);
    for o in &all {
        assert_eq!(sig(&reg, *o) & PRESSURE_CRITICAL, PRESSURE_CRITICAL);
    }
    cell.note_frames(1000);
    ipc::sync_pressure_signals(&mut reg.cx(), &mut jobs, Level::Normal);
    for o in &all {
        assert_eq!(sig(&reg, *o) & PRESSURE_NORMAL, PRESSURE_NORMAL);
    }
}

/// P16 (b): the level moved, and the walk that would bring the objects to it has not reached this job: an object made now is made at the level the ledger
/// is at, so the walk that passed (or will pass) its job leaves it as it is.
#[test]
fn an_object_made_after_the_level_moved_shows_the_level_the_ledger_is_at() {
    let (mut reg, mut jobs, cell) = world();
    let mut t = HandleTable::new(8);
    let job = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let p = Payer::unpoliced(job);
    cell.note_frames(0);
    assert_eq!(cell.level(), Level::Critical);
    assert_eq!(cell.shown(), Level::Normal);
    let h = ipc::pressure_object_create_in(
        &mut reg.cx(),
        &mut t,
        cell.shown(),
        &mut Quota::new(&mut jobs, p),
    )
    .unwrap();
    let o = t.get(h).unwrap().obj;
    assert_eq!(sig(&reg, o) & PRESSURE_CRITICAL, PRESSURE_CRITICAL);
}
