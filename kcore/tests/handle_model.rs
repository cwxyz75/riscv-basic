//! The handle table against a reference model, plus adversarial values.
mod common;
use abi::rights::Rights;
use abi::status::Status;
use abi::Handle;
use common::{Rng, SEEDS, STEPS};
use kcore::handle::HandleTable;
use kcore::ipc::{event_create, object_signal};
use std::collections::HashMap;

fn random_rights(rng: &mut Rng) -> Rights {
    match rng.below(6) {
        0 => Rights::SAME,
        1 => Rights(rng.below(0x400) as u32), // any valid subset
        2 => Rights(rng.below(0x400) as u32 | 1 << 20), // an unassigned bit
        3 => Rights::NONE,
        4 => Rights::EVENT,
        _ => Rights::ALL,
    }
}

#[test]
fn random_operations_agree_with_the_model() {
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut own_reg = kcore::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        let limit = 3 + rng.below(30) as usize;
        let mut table = HandleTable::new(limit);
        // model: live handle -> (object number, rights); object number -> reference count
        let mut live: HashMap<Handle, (u32, Rights)> = HashMap::new();
        let mut refs: HashMap<u32, u32> = HashMap::new();
        let mut closed: Vec<Handle> = Vec::new();
        let mut next_obj = 0u32;
        let mut ids = HashMap::new(); // object number -> ObjId, found through the table

        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            let mut handles: Vec<Handle> = live.keys().copied().collect();
            handles.sort_by_key(|h| h.0); // HashMap order is random; a failing seed must replay
            let pick = |rng: &mut Rng| handles[rng.below(handles.len() as u64) as usize];
            match rng.below(8) {
                0 | 1 => {
                    // create an event: the table inserts with the event's default rights
                    let result = event_create(&mut reg, &mut table);
                    if live.len() >= limit {
                        assert_eq!(result, Err(Status::Quota), "{ctx}");
                    } else {
                        let h = result.unwrap_or_else(|e| panic!("{ctx}: {e:?}"));
                        assert!(h.0 != 0, "{ctx}: zero handle");
                        assert!(
                            live.insert(h, (next_obj, Rights::EVENT)).is_none(),
                            "{ctx}: handle value reused while live"
                        );
                        refs.insert(next_obj, 1);
                        ids.insert(next_obj, table.get(h).unwrap().obj);
                        next_obj += 1;
                    }
                }
                2 if !handles.is_empty() => {
                    let h = pick(&mut rng);
                    assert_eq!(table.close(&mut reg, h), Ok(()), "{ctx}");
                    let (o, _) = live.remove(&h).unwrap();
                    *refs.get_mut(&o).unwrap() -= 1;
                    closed.push(h);
                }
                3 | 4 if !handles.is_empty() => {
                    let h = pick(&mut rng);
                    let want = random_rights(&mut rng);
                    let (o, have) = live[&h];
                    let result = table.duplicate(&mut reg, h, want);
                    let expect = if !have.contains(Rights::DUPLICATE) {
                        Err(Status::AccessDenied)
                    } else {
                        let new = if want == Rights::SAME {
                            Some(have)
                        } else if want.is_valid() && want.is_subset_of(have) {
                            Some(want)
                        } else {
                            None
                        };
                        match new {
                            None => Err(Status::AccessDenied),
                            Some(_) if live.len() >= limit => Err(Status::Quota),
                            Some(r) => Ok(r),
                        }
                    };
                    match (result, expect) {
                        (Ok(nh), Ok(r)) => {
                            assert!(live.insert(nh, (o, r)).is_none(), "{ctx}");
                            *refs.get_mut(&o).unwrap() += 1;
                            assert!(r.is_subset_of(have), "{ctx}: rights widened");
                        }
                        (Err(got), Err(want)) => assert_eq!(got, want, "{ctx}"),
                        (got, want) => panic!("{ctx}: duplicate gave {got:?}, model says {want:?}"),
                    }
                }
                5 if !handles.is_empty() => {
                    let h = pick(&mut rng);
                    let want = random_rights(&mut rng);
                    let (o, have) = live[&h];
                    let result = table.replace(&mut reg, h, want);
                    let new = if want == Rights::SAME {
                        Some(have)
                    } else if want.is_valid() && want.is_subset_of(have) {
                        Some(want)
                    } else {
                        None
                    };
                    match (result, new) {
                        (Ok(nh), Some(r)) => {
                            live.remove(&h);
                            closed.push(h);
                            assert!(live.insert(nh, (o, r)).is_none(), "{ctx}");
                            assert_ne!(nh, h, "{ctx}: replace returned the same value");
                        }
                        (Err(e), None) => {
                            assert_eq!(e, Status::AccessDenied, "{ctx}");
                            assert!(
                                table.get(h).is_ok(),
                                "{ctx}: a refused replace must leave the handle valid"
                            );
                        }
                        (got, want) => panic!("{ctx}: replace gave {got:?}, model says {want:?}"),
                    }
                }
                6 if !handles.is_empty() => {
                    // transfer out and straight back in (what a channel message does)
                    let h = pick(&mut rng);
                    let (o, have) = live[&h];
                    match table.remove_for_transfer(&mut reg, h) {
                        Ok(entry) => {
                            assert!(have.contains(Rights::TRANSFER), "{ctx}");
                            assert_eq!(entry.rights, have, "{ctx}");
                            live.remove(&h);
                            closed.push(h);
                            let nh = table.insert(&mut reg, entry.obj, entry.rights).unwrap();
                            live.insert(nh, (o, have));
                        }
                        Err(e) => {
                            assert!(!have.contains(Rights::TRANSFER), "{ctx}");
                            assert_eq!(e, Status::AccessDenied, "{ctx}");
                            assert!(table.get(h).is_ok(), "{ctx}");
                        }
                    }
                }
                _ => {}
            }
            // Adversarial values never resolve unless live.
            for _ in 0..4 {
                let v = Handle(rng.next());
                assert_eq!(
                    table.get(v).is_ok(),
                    live.contains_key(&v),
                    "{ctx}: forged {v:?}"
                );
            }
            assert_eq!(table.get(Handle::INVALID), Err(Status::BadHandle), "{ctx}");
            if !closed.is_empty() {
                let old = closed[rng.below(closed.len() as u64) as usize];
                assert_eq!(
                    table.get(old).is_ok(),
                    live.contains_key(&old),
                    "{ctx}: stale {old:?}"
                );
                if !live.contains_key(&old) {
                    assert_eq!(table.get(old), Err(Status::BadHandle), "{ctx}");
                }
            }
            // Agreement: every model handle is live with the same rights, and counts match.
            assert_eq!(table.len(), live.len(), "{ctx}");
            for (&h, &(o, r)) in &live {
                let e = table.get(h).unwrap();
                assert_eq!(e.rights, r, "{ctx}");
                assert_eq!(e.obj, ids[&o], "{ctx}: object identity");
            }
            let alive_objects = refs.values().filter(|&&n| n > 0).count();
            assert_eq!(reg.live(), alive_objects, "{ctx}: live objects");
            for (&o, &n) in &refs {
                assert_eq!(
                    reg.refs(ids[&o]).unwrap_or(0),
                    n,
                    "{ctx}: reference count of object {o}"
                );
            }
        }
        table.drain(&mut reg);
        assert!(table.is_empty());
        assert_eq!(
            reg.live(),
            0,
            "seed {seed}: objects leaked after draining the table"
        );
    }
}

#[test]
fn rights_escalation_is_refused() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(16);
    let e = event_create(&mut reg, &mut t).unwrap(); // DUPLICATE TRANSFER SIGNAL WAIT
                                                     // duplicate: cannot ask for a right the source lacks
    assert_eq!(
        t.duplicate(&mut reg, e, Rights::READ),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        t.duplicate(&mut reg, e, Rights(Rights::SIGNAL.0 | Rights::WRITE.0)),
        Err(Status::AccessDenied)
    );
    assert_eq!(
        t.duplicate(&mut reg, e, Rights(1 << 19)),
        Err(Status::AccessDenied),
        "a bit of another kind: the VMO's COMMIT (an event has no per-kind rights)"
    );
    // drop DUPLICATE with replace: the new handle cannot duplicate
    let weak = t.replace(&mut reg, e, Rights(Rights::SIGNAL.0)).unwrap();
    assert_eq!(
        t.duplicate(&mut reg, weak, Rights::SAME),
        Err(Status::AccessDenied),
        "no DUPLICATE right"
    );
    // replace cannot widen either, and an error leaves the handle valid
    assert_eq!(
        t.replace(&mut reg, weak, Rights::EVENT),
        Err(Status::AccessDenied)
    );
    assert!(t.get(weak).is_ok());
    // transfer needs the TRANSFER right
    assert_eq!(
        t.remove_for_transfer(&mut reg, weak),
        Err(Status::AccessDenied)
    );
    assert!(
        t.get(weak).is_ok(),
        "a refused transfer leaves the handle in place"
    );
    // signalling needs SIGNAL
    let wait_only = t.replace(&mut reg, weak, Rights::NONE).unwrap();
    assert_eq!(
        object_signal(&mut reg, &t, wait_only, 0, 1 << 24),
        Err(Status::AccessDenied)
    );
    t.drain(&mut reg);
    assert_eq!(reg.live(), 0);
}

#[test]
fn the_table_limit_is_enforced_and_changes_nothing() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(2);
    let a = event_create(&mut reg, &mut t).unwrap();
    let _b = event_create(&mut reg, &mut t).unwrap();
    assert_eq!(event_create(&mut reg, &mut t), Err(Status::Quota));
    assert_eq!(
        reg.live(),
        2,
        "a refused create must not leave an object behind"
    );
    assert_eq!(t.duplicate(&mut reg, a, Rights::SAME), Err(Status::Quota));
    assert_eq!(
        reg.refs(t.get(a).unwrap().obj),
        Some(1),
        "a refused duplicate takes no reference"
    );
    t.close(&mut reg, a).unwrap();
    assert!(
        event_create(&mut reg, &mut t).is_ok(),
        "room again after a close"
    );
    t.drain(&mut reg);
    assert_eq!(reg.live(), 0);
}

#[test]
fn handle_values_encode_slot_and_generation() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(16);
    let h1 = event_create(&mut reg, &mut t).unwrap();
    assert_eq!(h1.0, 1, "first slot, generation 0: value 0x1");
    t.close(&mut reg, h1).unwrap();
    let h2 = event_create(&mut reg, &mut t).unwrap();
    assert_eq!(
        h2.0, 0x0000_0000_0100_0001,
        "same slot, generation 1 (shifted past the 24 slot bits)"
    );
    assert_eq!(
        t.get(h1),
        Err(Status::BadHandle),
        "the old value no longer works"
    );
    let h3 = event_create(&mut reg, &mut t).unwrap();
    assert_eq!(h3.0, 2, "second slot");
    assert_eq!(
        t.get(Handle(0x00ff_ffff)),
        Err(Status::BadHandle),
        "slot far beyond the table"
    );
    t.drain(&mut reg);
}

#[test]
fn a_slot_whose_generation_would_wrap_is_retired_so_no_stale_value_comes_back() {
    // One slot used over and over: the generation counts up, and at the end of its range the
    // slot is taken out of service instead of wrapping to a value an old handle still holds.
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    // (the generation fast-forwarded to 2^40 - 2: the slot has two uses left, instead of 2^40)
    let mut t = HandleTable::starting_at_generation(4, (1 << 40) - 2);
    let first = event_create(&mut reg, &mut t).unwrap();
    t.close(&mut reg, first).unwrap();
    let mut seen_slot0 = 1u64;
    let mut last_slot0 = first;
    loop {
        let h = event_create(&mut reg, &mut t).unwrap();
        if h.0 & 0xff_ffff != 1 {
            // slot 0 was retired: the next handle came from another slot
            assert_eq!(h.0 & 0xff_ffff, 2, "the replacement slot");
            t.close(&mut reg, h).unwrap();
            break;
        }
        assert_ne!(h, first, "a generation was reused after {seen_slot0} uses");
        seen_slot0 += 1;
        last_slot0 = h;
        t.close(&mut reg, h).unwrap();
        assert!(seen_slot0 <= 4, "the slot was never retired");
    }
    assert_eq!(seen_slot0, 2, "every generation of the slot was used once");
    assert_eq!(t.get(last_slot0), Err(Status::BadHandle));
    assert_eq!(t.get(first), Err(Status::BadHandle));
    // the table still holds its full limit of live handles (it just uses a fresh slot)
    for _ in 0..4 {
        event_create(&mut reg, &mut t).unwrap();
    }
    assert!(
        event_create(&mut reg, &mut t).is_err(),
        "the limit is still 4"
    );
    t.drain(&mut reg);
}

#[test]
fn a_table_grows_to_a_hundred_thousand_live_handles_and_slot_numbers_pass_8191() {
    // AB1: 24 slot bits; the table grows on demand (nothing is sized for the limit)
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(kcore::handle::MAX_SLOTS);
    // (the registry holds at most MAX_OBJECTS objects, so the handles are duplicates of one event: a handle is not an object)
    let first = event_create(&mut reg, &mut t).unwrap();
    let mut hs = vec![first];
    for _ in 1..100_000 {
        hs.push(t.duplicate(&mut reg, first, Rights::SAME).unwrap());
    }
    assert_eq!(reg.live(), 1);
    assert_eq!(t.len(), 100_000);
    let mut distinct: Vec<u64> = hs.iter().map(|h| h.0).collect();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct.len(), 100_000, "every handle value differs");
    assert!(
        hs.iter().any(|h| h.0 & 0xff_ffff > 8191),
        "slot numbers above the old 13-bit limit are in use"
    );
    assert!(hs.iter().all(|h| t.get(*h).is_ok()));
    // closing and reusing: the old values die, the new ones differ in generation
    let victim = hs[99_999];
    t.close(&mut reg, victim).unwrap();
    assert_eq!(t.get(victim), Err(Status::BadHandle));
    let again = event_create(&mut reg, &mut t).unwrap();
    assert_eq!(
        again.0 & 0xff_ffff,
        victim.0 & 0xff_ffff,
        "the slot is reused"
    );
    assert_ne!(again, victim, "with a new generation");
    assert_eq!(again.0 >> 24, 1);
    t.drain(&mut reg);
    assert_eq!(reg.live(), 0);
}

#[test]
fn a_handle_value_keeps_its_forty_bit_generation_in_the_high_bits() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    // a slot one use from retirement: its last handle carries generation 2^40 - 1 in bits 24 to 63
    let mut t = HandleTable::starting_at_generation(4, (1 << 40) - 1);
    let h = event_create(&mut reg, &mut t).unwrap();
    assert_eq!(h.0 >> 24, (1 << 40) - 1);
    assert_eq!(h.0 & 0xff_ffff, 1);
    t.close(&mut reg, h).unwrap();
    assert_eq!(t.get(h), Err(Status::BadHandle));
    let next = event_create(&mut reg, &mut t).unwrap();
    assert_eq!(
        next.0 & 0xff_ffff,
        2,
        "the exhausted slot is retired, not wrapped"
    );
    t.drain(&mut reg);
}

#[test]
fn a_table_drained_in_slices_gives_back_what_a_whole_drain_does() {
    // T206: a process's teardown closes its handles a slice at a time, with the big lock let go between slices. Any slice size ends with every object
    // released, every slice closes at most its budget, and a drained table is done at once.
    for budget in [1usize, 2, 3, 7, 64, 1000] {
        let mut own_reg = kcore::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        let mut t = HandleTable::new(500);
        let all: Vec<Handle> = (0..300)
            .map(|_| event_create(&mut reg, &mut t).unwrap())
            .collect();
        // some slots are free holes (closed handles), so a slice cannot count slots
        for h in all.iter().step_by(3) {
            let _ = t.close(&mut reg, *h);
        }
        let before = t.len();
        assert!(
            before > 150 && reg.live() == before,
            "{} {}",
            before,
            reg.live()
        );
        let mut slices = 0;
        loop {
            let live_before = t.len();
            let done = t.drain_some(&mut reg, budget);
            assert!(
                live_before - t.len() <= budget,
                "a slice closed more than its budget"
            );
            slices += 1;
            if done {
                break;
            }
            assert!(slices < 100_000, "never finishes");
        }
        assert_eq!(t.len(), 0, "budget {budget}: handles left");
        assert_eq!(reg.live(), 0, "budget {budget}: objects left");
        // (a drained table is scanned again from the start: nothing in it, so it ends)
        while !t.drain_some(&mut reg, budget) {}
        if budget == 1 {
            assert!(slices >= before, "one at a time takes a slice per handle");
        }
    }
}

#[test]
fn a_slice_of_a_mostly_empty_table_is_bounded_by_the_slots_it_looks_at() {
    // T206 review: a process that opened many handles and closed most of them leaves a table of holes; a slice looks at `budget` slots, not at every one
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut t = HandleTable::new(5000);
    let all: Vec<Handle> = (0..2000)
        .map(|_| event_create(&mut reg, &mut t).unwrap())
        .collect();
    for h in &all[..1990] {
        t.close(&mut reg, *h).unwrap();
    }
    assert_eq!(t.len(), 10);
    let mut slices = 0;
    while !t.drain_some(&mut reg, 100) {
        slices += 1;
        assert!(slices < 1000);
    }
    assert!(slices >= 19, "2000 slots at 100 a slice: {slices} slices");
    assert_eq!((t.len(), reg.live()), (0, 0));
    // a drained table drains again: the cursor started over
    let e = event_create(&mut reg, &mut t).unwrap();
    let _ = e;
    t.drain(&mut reg);
    assert_eq!(
        (t.len(), reg.live()),
        (0, 0),
        "a second drain closes what the table gained"
    );
}

/// OSP3: the readers' copy of the table (`kcore::hview`, found with no lock) is the table: after every operation, for every handle value the run ever
/// made (live, closed, replaced, moved out), the lock-free lookup gives what the table's own lookup gives, rights included (INVARIANTS H2, H3). The
/// races between a writer and readers are `hview_concurrency`'s; this is the sequential half.
#[test]
fn the_published_cells_agree_with_the_table_after_every_operation() {
    use kcore::hview::{lookup_in, FixedDir};
    for seed in 0..SEEDS {
        let mut rng = Rng::new(seed);
        let mut own_reg = kcore::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        let dir = std::sync::Arc::new(FixedDir::new(64));
        let mut table = HandleTable::with_dir(
            24,
            std::sync::Arc::new(kcore::handle::Growth::new()),
            dir.clone(),
        );
        let mut ever: Vec<Handle> = Vec::new();
        for step in 0..STEPS {
            let ctx = format!("seed {seed} step {step}");
            let mut live: Vec<Handle> = table.handle_values().collect();
            live.sort_by_key(|h| h.0);
            match rng.below(7) {
                0 | 1 => {
                    if let Ok(h) = event_create(&mut reg, &mut table) {
                        ever.push(h);
                    }
                }
                2 if !live.is_empty() => {
                    let h = live[rng.below(live.len() as u64) as usize];
                    table.close(&mut reg, h).unwrap();
                }
                3 | 4 if !live.is_empty() => {
                    let h = live[rng.below(live.len() as u64) as usize];
                    if let Ok(n) = table.duplicate(&mut reg, h, random_rights(&mut rng)) {
                        ever.push(n);
                    }
                }
                5 if !live.is_empty() => {
                    let h = live[rng.below(live.len() as u64) as usize];
                    if let Ok(n) = table.replace(&mut reg, h, random_rights(&mut rng)) {
                        ever.push(n);
                    }
                }
                6 if !live.is_empty() => {
                    // out of the table (a message carries it) and back in
                    let h = live[rng.below(live.len() as u64) as usize];
                    if let Ok(e) = table.remove_for_transfer(&mut reg, h) {
                        assert!(
                            lookup_in(&*dir, h).is_err(),
                            "{ctx}: a handle moved out is still published"
                        );
                        if let Ok(n) = table.insert(&mut reg, e.obj, e.rights) {
                            ever.push(n);
                        }
                    }
                }
                _ => {}
            }
            for &h in &ever {
                assert_eq!(lookup_in(&*dir, h), table.get(h), "{ctx}: {h:?}");
            }
        }
        // (forged values: no slot, a slot never made, the zero handle, a generation that was never reached)
        for v in [0u64, 1 << 40, u64::MAX, 63 + 1, (5 << 24) | 1] {
            assert_eq!(
                lookup_in(&*dir, Handle(v)),
                table.get(Handle(v)),
                "seed {seed}: forged {v:#x}"
            );
        }
    }
}

/// OSP3, CNT1: the readers' copy follows a slot to the end of its generations (the slot retires, its cell reads as free at the last generation for good), and a
/// drain (a process's end, in slices) frees every cell: no stale or forged value of a retired or drained slot is found.
#[test]
fn the_published_cells_follow_a_retired_slot_and_a_drain() {
    use kcore::hview::{lookup_in, FixedDir};
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let dir = std::sync::Arc::new(FixedDir::new(8));
    let mut t = HandleTable::with_dir(
        4,
        std::sync::Arc::new(kcore::handle::Growth::new()),
        dir.clone(),
    );
    t.set_first_generation((1 << 40) - 2);
    let mut seen = Vec::new();
    let mut slot0 = 0;
    loop {
        let h = event_create(&mut reg, &mut t).unwrap();
        if h.0 & 0xff_ffff != 1 {
            seen.push(h);
            break;
        }
        slot0 += 1;
        assert_eq!(lookup_in(&*dir, h), t.get(h));
        seen.push(h);
        t.close(&mut reg, h).unwrap();
        assert!(slot0 <= 4, "the slot was never retired");
    }
    assert_eq!(slot0, 2);
    for &h in &seen[..2] {
        assert_eq!(lookup_in(&*dir, h), Err(Status::BadHandle));
    }
    // (a value at the last generation of the retired slot is not a handle either)
    assert_eq!(
        lookup_in(&*dir, Handle((((1u64 << 40) - 1) << 24) | 1)),
        Err(Status::BadHandle)
    );
    // fill the table, drain it in slices: every cell is free after
    let mut made = vec![*seen.last().unwrap()];
    while let Ok(h) = event_create(&mut reg, &mut t) {
        made.push(h);
    }
    for &h in &made {
        assert_eq!(lookup_in(&*dir, h), t.get(h));
        assert!(lookup_in(&*dir, h).is_ok());
    }
    while !t.drain_some(&mut reg, 1) {}
    for &h in made.iter().chain(&seen) {
        assert_eq!(
            lookup_in(&*dir, h),
            Err(Status::BadHandle),
            "{h:?} after the drain"
        );
    }
}
