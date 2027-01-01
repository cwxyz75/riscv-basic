//! ORG1: an independent oracle for the references of the registry (INVARIANTS KT9, IF1). The registry keeps a count of references in each slot; this test
//! never reads how it moves it. After every run of random closes, writes, reads and partial payments of the dying list, and once the list is **paid to the
//! end**, every live object's count must equal what the *holders* say: the handles in the tables that name it plus the entries of the queues that name it
//! (counted by walking the objects' own queues: `Object::held`). A lost reference leaves a count above the holders' (a leak); a doubled one, below (a use
//! after free in waiting). The in-flight count of each object (IF1) must equal its queued entries; and the end, with every handle closed and the cycles swept,
//! leaves no object, no in-flight entry and nothing on the meter.
mod common;
use abi::Handle;
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc::{channel_create, channel_read, channel_write, event_create};
use kcore::object::{ObjId, Object, RELEASE_UNITS};
use std::collections::BTreeMap;

/// What the holders say: the references each live object has from the tables and from the queues.
fn holders(
    reg: &kcore::object::Registry<kcore::ipc::KObj>,
    tables: &[&HandleTable],
) -> (BTreeMap<ObjId, u32>, BTreeMap<ObjId, u32>) {
    let mut held: BTreeMap<ObjId, u32> = BTreeMap::new();
    for t in tables {
        for o in t.objects() {
            *held.entry(o).or_default() += 1;
        }
    }
    let mut queued: BTreeMap<ObjId, u32> = BTreeMap::new();
    for &id in reg.live_ids().iter() {
        reg.with_obj(id, |o| {
            o.held(&mut |r| *queued.entry(r).or_default() += 1);
        });
    }
    (held, queued)
}

fn audit(reg: &kcore::object::Registry<kcore::ipc::KObj>, tables: &[&HandleTable], ctx: &str) {
    let (held, queued) = holders(reg, tables);
    for &id in reg.live_ids().iter() {
        let want = held.get(&id).copied().unwrap_or(0) + queued.get(&id).copied().unwrap_or(0);
        assert_eq!(
            reg.refs(id),
            Some(want),
            "{ctx}: the count of {id:?} is not its holders' (tables {}, queues {})",
            held.get(&id).copied().unwrap_or(0),
            queued.get(&id).copied().unwrap_or(0)
        );
        assert_eq!(
            reg.shared().infl(id),
            queued.get(&id).copied().unwrap_or(0),
            "{ctx}: the in-flight count of {id:?} is not its queued entries"
        );
    }
    for id in held.keys().chain(queued.keys()) {
        assert!(
            reg.is_alive(*id),
            "{ctx}: a holder names {id:?}, which is gone"
        );
    }
}

/// The leak oracle of the dying lists: with every list paid, no reference is owed and no shell is outstanding. A shell that no list holds any more is out of
/// `live`, the meter and the ledger, so this is the one count that shows it (`Shared::dying_owed`; the suite reads it as `debug_stat` 326).
fn assert_nothing_owed(reg: &kcore::object::Registry<kcore::ipc::KObj>, ctx: &str) {
    assert_eq!(
        reg.dying_owed(),
        (0, 0),
        "{ctx}: (references owed, shells outstanding) with every list paid"
    );
}

fn run(seed: u64) {
    let mut rng = Rng::new(seed);
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(256);
    let mut chans: Vec<Handle> = Vec::new();
    for step in 0..STEPS {
        let ctx = format!("seed {seed} step {step}");
        let live_handles: Vec<Handle> = t.handle_values().collect();
        match rng.below(10) {
            0 | 1 if live_handles.len() < 120 => {
                let (a, b) = channel_create(&mut reg, &mut t).unwrap();
                chans.push(a);
                chans.push(b);
            }
            2 if live_handles.len() < 120 => {
                let _ = event_create(&mut reg, &mut t).unwrap();
            }
            3 | 4 if live_handles.len() > 1 => {
                // write one or two handles (not the channel's own) into a channel
                let ch = live_handles[rng.below(live_handles.len() as u64) as usize];
                let x = live_handles[rng.below(live_handles.len() as u64) as usize];
                if ch != x {
                    let _ = channel_write(&mut reg, &mut t, ch, b"m", &[x]);
                }
            }
            5 | 6 if !live_handles.is_empty() => {
                // a close: its references are pushed and paid in part
                let h = live_handles[rng.below(live_handles.len() as u64) as usize];
                let _ = t.close_bounded(&mut reg, h);
            }
            7 if !live_handles.is_empty() => {
                let ch = live_handles[rng.below(live_handles.len() as u64) as usize];
                let _ = channel_read(&mut reg, &mut t, ch, 64, 8);
            }
            8 => {
                // a slice of the list, as another section of the call would pay it
                let _ = reg.release_step(1 + rng.below(RELEASE_UNITS as u64 / 4 + 1) as usize);
            }
            _ => {}
        }
        if step % 7 == 0 {
            // (the list paid to the end: only then do the holders account for every count)
            while !reg.release_step(RELEASE_UNITS) {}
            audit(&reg, &[&t], &ctx);
            assert_nothing_owed(&reg, &ctx);
        }
    }
    // the end: every handle closed, the list paid, what cycles keep alive swept
    for h in t.handle_values().collect::<Vec<_>>() {
        t.close(&mut reg, h).unwrap();
    }
    while !reg.release_step(RELEASE_UNITS) {}
    audit(&reg, &[&t], &format!("seed {seed} end"));
    reg.sweep(&[]);
    while !reg.release_step(RELEASE_UNITS) {}
    drop(reg.take_cleanups());
    assert_nothing_owed(&reg, &format!("seed {seed} end"));
    assert_eq!(reg.live(), 0, "seed {seed}: objects left");
    assert_eq!(reg.shared().inflight(), 0, "seed {seed}: in flight left");
    assert_eq!(
        reg.queued_bytes_scan(),
        0,
        "seed {seed}: the meter is not 0"
    );
}

#[test]
fn every_count_is_what_its_holders_say() {
    for seed in 0..SEEDS {
        run(seed);
    }
}

/// Two calls' dying lists live at once (ORG1, OD353): each operation runs in the section of one of two callers, whose list the registry holds while the section
/// runs (`install_dying`) and gives back at its end; a payment pays the list of the caller that makes it, so what the other began stays on the other's list. The
/// properties: a caller's payment never touches the other's shells (the counts owed fall only by what it paid and its list ends empty), the holders' count of
/// references is exact whenever both lists are paid, and at the end both are empty with nothing owed. Negative control `fault-dying-leak-shell` (a finished
/// body is left in its slot with no list: only the shells outstanding show it; `fault-dying-shared` needs two threads: `dying_list_concurrency`).
fn run_two(seed: u64) {
    use kcore::dying::Dying;
    let mut rng = Rng::new(seed ^ 0x5eed);
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(256);
    let mut lists = [Dying::new(), Dying::new()];
    let mut chans: Vec<Handle> = Vec::new();
    // (runs `f` as caller `who`: its list installed for the length of the section, and taken back after it)
    macro_rules! as_caller {
        ($who:expr, $f:expr) => {{
            let who: usize = $who;
            let held = reg.install_dying(lists[who]);
            debug_assert!(held.is_empty(), "the registry held a list between sections");
            let r = $f;
            lists[who] = reg.install_dying(Dying::new());
            r
        }};
    }
    for step in 0..STEPS {
        let ctx = format!("seed {seed} step {step}");
        let who = rng.below(2) as usize;
        let live_handles: Vec<Handle> = t.handle_values().collect();
        match rng.below(10) {
            0 | 1 if live_handles.len() < 120 => {
                let (a, b) = as_caller!(who, channel_create(&mut reg, &mut t).unwrap());
                chans.push(a);
                chans.push(b);
            }
            2 if live_handles.len() < 120 => {
                let _ = as_caller!(who, event_create(&mut reg, &mut t).unwrap());
            }
            3 | 4 if live_handles.len() > 1 => {
                let ch = live_handles[rng.below(live_handles.len() as u64) as usize];
                let x = live_handles[rng.below(live_handles.len() as u64) as usize];
                if ch != x {
                    let _ = as_caller!(who, channel_write(&mut reg, &mut t, ch, b"m", &[x]));
                }
            }
            5 | 6 if !live_handles.is_empty() => {
                let h = live_handles[rng.below(live_handles.len() as u64) as usize];
                let _ = as_caller!(who, t.close_bounded(&mut reg, h));
            }
            7 if !live_handles.is_empty() => {
                let ch = live_handles[rng.below(live_handles.len() as u64) as usize];
                let _ = as_caller!(who, channel_read(&mut reg, &mut t, ch, 64, 8));
            }
            8 => {
                // a partial payment by one caller: the other's list is not looked at
                let other = lists[1 - who];
                let _ = as_caller!(
                    who,
                    reg.release_step(1 + rng.below(RELEASE_UNITS as u64 / 4 + 1) as usize)
                );
                assert_eq!(
                    lists[1 - who],
                    other,
                    "{ctx}: a payment touched the other caller's list"
                );
            }
            9 => {
                // (HR2) a caller that may not pay hands its whole list over, twice running so that a second is put on a first, and the other adopts
                // both: nothing is lost or paid twice (the audits below)
                lists[who].orphan(reg.shared());
                assert!(lists[who].is_quiet(), "{ctx}: a handed list is not empty");
                if rng.below(2) == 0 {
                    lists[1 - who].orphan(reg.shared());
                }
                let mut taken = lists[1 - who];
                taken.adopt(reg.shared());
                lists[1 - who] = taken;
                assert!(
                    !reg.shared().orphans_pending(),
                    "{ctx}: a list handed over was left"
                );
            }
            _ => {}
        }
        if step % 11 == 0 {
            // (one caller pays its list to the end: the other's shells are still owed, so the counts are not 0 unless it has none)
            let before = reg.dying_owed();
            as_caller!(who, while !reg.release_step(RELEASE_UNITS) {});
            assert!(lists[who].is_empty(), "{ctx}: a paid list is not empty");
            let (refs, shells) = reg.dying_owed();
            assert!(
                refs <= before.0 && shells <= before.1,
                "{ctx}: a payment raised what is owed ({before:?} to {:?})",
                (refs, shells)
            );
            if lists[1 - who].is_empty() {
                assert_nothing_owed(&reg, &ctx);
            } else {
                assert!(
                    shells > 0,
                    "{ctx}: the other caller's shells are not counted"
                );
            }
            // (both paid: the holders account for every count)
            as_caller!(1 - who, while !reg.release_step(RELEASE_UNITS) {});
            assert_nothing_owed(&reg, &ctx);
            audit(&reg, &[&t], &ctx);
        }
    }
    for h in t.handle_values().collect::<Vec<_>>() {
        let who = rng.below(2) as usize;
        as_caller!(who, t.close(&mut reg, h).unwrap());
    }
    for who in 0..2 {
        as_caller!(who, while !reg.release_step(RELEASE_UNITS) {});
    }
    audit(&reg, &[&t], &format!("seed {seed} end"));
    reg.sweep(&[]);
    for who in 0..2 {
        as_caller!(who, while !reg.release_step(RELEASE_UNITS) {});
    }
    drop(reg.take_cleanups());
    assert_nothing_owed(&reg, &format!("seed {seed} end"));
    assert_eq!(reg.live(), 0, "seed {seed}: objects left");
    assert_eq!(reg.shared().inflight(), 0, "seed {seed}: in flight left");
    assert_eq!(
        reg.queued_bytes_scan(),
        0,
        "seed {seed}: the meter is not 0"
    );
}

#[test]
fn two_calls_dying_lists_live_at_once_keep_their_own_shells_and_every_count() {
    for seed in 0..SEEDS {
        run_two(seed);
    }
}
