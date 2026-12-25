//! MM10: the reachability sweep in slices, against the full object graph. Random operations (make events and channels, send handles through
//! queues, read them back out, duplicate, close, move handles between two tables, make cycles) are interleaved with one-object slices of a
//! running sweep. The properties:
//!  * nothing reachable is ever freed: after every operation, every handle's object is alive and so is everything an alive object holds;
//!  * every unreachable cycle is freed: once the handles are closed and two sweeps have run, nothing is left;
//!  * the barrier is what makes the first one true: `HandleTable::insert` shades its object (mutation-checked: without it a handle moved
//!    out of a queue mid-sweep loses its object).
mod common;
use abi::rights::Rights;
use abi::Handle;
use common::Rng;
use kcore::handle::HandleTable;
use kcore::ipc::{channel_create, channel_read, channel_write, event_create};
use kcore::object::{Object, ObjsCx, SweepStep};
use kcore::sweep::Sweep;

fn run_step(reg: &mut ObjsCx<'_, kcore::ipc::KObj>, sw: &mut Sweep, budget: usize) -> SweepStep {
    reg.collecting(|cx| sw.step(cx, budget))
}

fn assert_reachable_is_alive(
    reg: &kcore::object::Registry<kcore::ipc::KObj>,
    tables: &[&HandleTable],
    ctx: &str,
) {
    let mut work: Vec<_> = tables.iter().flat_map(|t| t.objects()).collect();
    let mut seen = std::collections::BTreeSet::new();
    while let Some(id) = work.pop() {
        if !seen.insert(id) {
            continue;
        }
        reg.with_obj(id, |obj| obj.held(&mut |r| work.push(r)))
            .unwrap_or_else(|| {
                panic!("{ctx}: an object reachable from a handle was freed: {id:?}")
            });
    }
}

#[test]
fn nothing_reachable_is_freed_and_every_cycle_is_between_two_sweeps() {
    for seed in 1..=60u64 {
        let mut rng = Rng::new(seed);
        let mut own_reg = kcore::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        let mut sw = Sweep::new();
        let mut tables = [HandleTable::new(300), HandleTable::new(300)];
        // the tables whose roots a pending sweep has yet to shade (T206)
        let mut unscanned: Vec<usize> = Vec::new();
        let mut root_cursor = 0usize;
        // a process that has died and whose table is being closed in slices: out of the roots (T206 plan 1, item 6), its handles still hold objects
        let mut dying: Option<HandleTable> = None;
        for step in 0..1500 {
            let ctx = format!("seed {seed} step {step}");
            let ti = rng.below(2) as usize;
            let handles: Vec<Handle> = {
                let mut v: Vec<Handle> = tables[ti].handle_values().collect();
                v.sort_by_key(|h| h.0);
                v
            };
            let pick = |rng: &mut Rng| handles[rng.below(handles.len() as u64) as usize];
            match rng.below(16) {
                0 => {
                    let _ = event_create(&mut reg, &mut tables[ti]);
                }
                1 => {
                    let _ = channel_create(&mut reg, &mut tables[ti]);
                }
                2 | 3 if handles.len() >= 2 => {
                    // send a handle (maybe an end of the same channel: cycles) through a channel
                    let (c, h) = (pick(&mut rng), pick(&mut rng));
                    let _ = channel_write(&mut reg, &mut tables[ti], c, b"", &[h]);
                }
                4 | 5 if !handles.is_empty() => {
                    // read a message: its handles come out into the table (the handle the barrier must shade)
                    let c = pick(&mut rng);
                    let _ = channel_read(&mut reg, &mut tables[ti], c, 16, 8);
                }
                6 if !handles.is_empty() => {
                    let h = pick(&mut rng);
                    let _ = tables[ti].duplicate(&mut reg, h, Rights::SAME);
                }
                7 | 8 if !handles.is_empty() => {
                    let h = pick(&mut rng);
                    let _ = tables[ti].close(&mut reg, h);
                }
                9 if !handles.is_empty() => {
                    // move a handle to the other table
                    let h = pick(&mut rng);
                    if let Ok(e) = tables[ti].remove_for_transfer(&mut reg, h) {
                        tables[1 - ti]
                            .insert(&mut reg, e.obj, e.rights)
                            .expect("room");
                    }
                }
                10 => {
                    // a process dies: its table is drained (every handle closed at once)
                    if rng.below(8) == 0 {
                        tables[ti].drain(&mut reg);
                    }
                }
                11 => {
                    // the teardown's whole sweep, in the middle of a sliced one (it finishes that one first)
                    if rng.below(4) == 0 {
                        for ti in unscanned.drain(..) {
                            for o in tables[ti].objects() {
                                sw.shade_root(reg.shared(), o);
                            }
                        }
                        root_cursor = 0;
                        sw.roots_done();
                        let roots: Vec<_> = tables.iter().flat_map(|t| t.objects()).collect();
                        reg.collecting(|cx| sw.sweep(cx, &roots));
                    }
                }
                14 if dying.is_none() => {
                    // a process dies: its table leaves the roots, and is closed a few slots at a time from now on
                    dying = Some(std::mem::replace(&mut tables[ti], HandleTable::new(300)));
                }
                15 => {
                    if let Some(t) = dying.as_mut() {
                        if t.drain_some(&mut reg, 1 + rng.below(3) as usize) {
                            dying = None;
                        }
                    }
                }
                _ => {
                    // a slice of the sweep: start one if none runs and some garbage may exist
                    if !reg.sweep_active() {
                        if rng.below(2) == 0 {
                            sw.begin_pending(reg.shared());
                            unscanned = vec![0, 1];
                            if rng.below(2) == 0 {
                                unscanned.reverse();
                            }
                        } else {
                            let roots: Vec<_> = tables.iter().flat_map(|t| t.objects()).collect();
                            sw.begin(reg.shared(), &roots);
                        }
                    }
                    // (a pending sweep's roots arrive one table per slice)
                    if let Some(&ti) = unscanned.last() {
                        // (T206: a table's slots a few at a time, the cursor kept between slices)
                        let len = tables[ti].slot_count();
                        let to = len.min(root_cursor + 1 + rng.below(4) as usize);
                        for o in tables[ti].objects_in(root_cursor, to) {
                            sw.shade_root(reg.shared(), o);
                        }
                        if to >= len {
                            unscanned.pop();
                            root_cursor = 0;
                            if unscanned.is_empty() {
                                sw.roots_done();
                            }
                        } else {
                            root_cursor = to;
                        }
                    }
                    let budget = 1 + rng.below(4) as usize;
                    let _ = run_step(&mut reg, &mut sw, budget);
                }
            }
            assert_reachable_is_alive(&reg, &[&tables[0], &tables[1]], &ctx);
        }
        // (the dying table's closes go on: a stale id of an object the sweep freed first is skipped, never another object's)
        if let Some(t) = dying.as_mut() {
            t.drain(&mut reg);
        }
        // everything is closed: what counting cannot free, two sweeps do
        for t in tables.iter_mut() {
            let hs: Vec<Handle> = t.handle_values().collect();
            for h in hs {
                let _ = t.close(&mut reg, h);
            }
        }
        for ti in unscanned.drain(..) {
            for o in tables[ti].objects() {
                sw.shade_root(reg.shared(), o);
            }
        }
        sw.roots_done();
        for _ in 0..2 {
            while reg.sweep_active() {
                let _ = run_step(&mut reg, &mut sw, 3);
            }
            let roots: Vec<_> = Vec::new();
            sw.begin(reg.shared(), &roots);
            while let SweepStep::More = run_step(&mut reg, &mut sw, 3) {}
        }
        assert_eq!(
            reg.live(),
            0,
            "seed {seed}: every unreachable object is freed"
        );
    }
}

#[test]
fn an_object_made_while_a_sweep_runs_is_born_marked() {
    use kcore::ipc::KObj;
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    let mut sw = Sweep::new();
    assert!(sw.begin(reg.shared(), &[]));
    // made during marking, with no handle at all: only the birth mark keeps it from being freed as unreachable
    let id = reg.create(KObj::Vmo(kcore::aspace::VmoRef { id: 0, uid: 0 }, 0));
    while let SweepStep::More = run_step(&mut reg, &mut sw, 1) {}
    assert!(
        reg.is_alive(id),
        "an object made during a sweep survives that sweep"
    );
    // the next sweep, started after its birth, finds it unreachable
    assert_eq!(reg.sweep(&[]), 1);
    assert!(!reg.is_alive(id));
}

/// OSP4 phase 2 (SW1): a handle in flight (taken out of its table, not yet in another) is kept by a grey shade made through `Shared` alone, on another
/// thread that holds no `&mut Registry`: the marker finds the grey slot, the pass does not end while it is grey, and the object survives the pass
/// although no table holds it. Negative control: without the shade the pass frees it.
#[test]
fn a_handle_in_flight_shaded_through_shared_keeps_its_object() {
    for shade in [true, false] {
        let mut own_reg = kcore::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        let mut sw = Sweep::new();
        let mut t = HandleTable::new(8);
        let ev = event_create(&mut reg, &mut t).unwrap();
        let id = t.objects().next().unwrap();
        // (out of its table before the pass begins: its own barrier is a no-op then, so only the shade below can keep it)
        let e = t.take_back(&mut reg, ev).unwrap();
        assert!(sw.begin_pending(reg.shared()));
        // the barrier, from another thread, through the shared part only
        let shared = reg.shared().clone();
        std::thread::spawn(move || {
            if shade {
                shared.shade(id);
            }
        })
        .join()
        .unwrap();
        // the roots are the (now empty) table
        sw.roots_done();
        while let SweepStep::More = run_step(&mut reg, &mut sw, 1) {}
        assert_eq!(
            reg.is_alive(id),
            shade,
            "a grey object is kept, a white one in flight is not (shade: {shade})"
        );
        assert_eq!(reg.shared().greys(), 0, "a pass ends with no grey slot");
        if shade {
            let _ = t.insert(&mut reg, e.obj, e.rights).unwrap();
        }
    }
}

/// T206 B, ORG1: closing the head of a chain of 10,000 channels (each queues both ends of the next) is many bounded sections, not one: the references the
/// closer gave up are on its own dying list and paid by it in slices of `RELEASE_UNITS`: no call destroys more than twice the unit budget (the owed
/// references of the last call, then the one it was given), the list shrinks to nothing, and everything is freed at the end. A stale owed id (a sweep freed the object first) is skipped.
#[test]
fn a_close_that_frees_a_chain_is_paid_in_bounded_slices() {
    for with_sweep in [false, true] {
        let n = 10_000;
        let mut own_reg = kcore::ipc::KOwned::new();
        let mut reg = own_reg.cx();
        let mut sw = Sweep::new();
        reg.set_caps(4 * n, 1 << 30);
        let mut t = HandleTable::new(16);
        let mut next: Option<(Handle, Handle)> = None;
        for _ in 0..n {
            let (a, b) = channel_create(&mut reg, &mut t).unwrap();
            if let Some((na, nb)) = next {
                channel_write(&mut reg, &mut t, a, b"", &[na, nb]).unwrap();
            }
            // (the table keeps only the head of what it has built so far: the previous pair is in `b`'s queue)
            if let Some((na, nb)) = next {
                let _ = (na, nb);
            }
            next = Some((a, b));
        }
        let created = reg.live();
        assert_eq!(created, 2 * n);
        let mut calls = 0;
        loop {
            if with_sweep && calls == 3 {
                // a sweep (no roots but this table's objects) runs between the slices: it may free owed targets first
                let roots: Vec<_> = t.objects().collect();
                reg.collecting(|cx| sw.sweep(cx, &roots));
            }
            let before = reg.live();
            let slices = reg.slices_paid();
            let done = t.drain_some(&mut reg, 4);
            calls += 1;
            let freed = before.saturating_sub(reg.live());
            assert!(
                reg.slices_paid() - slices <= 2,
                "a call paid {} slices of owed references",
                reg.slices_paid() - slices
            );
            assert!(
                freed <= 2 * kcore::object::RELEASE_UNITS,
                "freed {freed} in one call"
            );
            if done && !reg.dying().pending() {
                break;
            }
            assert!(calls < 10_000, "no progress");
        }
        assert!(
            with_sweep || calls > created / (2 * kcore::object::RELEASE_UNITS),
            "{calls} calls for a chain of {created}"
        );
        assert_eq!(reg.live(), 0);
        assert_eq!(
            reg.dying_owed(),
            (0, 0),
            "the leak oracle: nothing owed after the chain is paid"
        );
    }
}

/// OSP3: a handle inserted **under another hart's sweep slice** shades its object. Two threads, with the locks of the kernel's order (the object lock, then a
/// table's `HT`): the sweeper scans one table's roots in a slice, a reader on another hart then reads a message out of a channel into that same
/// (already scanned) table (`HandleTable::insert`, under that table's lock), and only then does the sweeper go on with the rest of the roots and the
/// marking. The event the message carried is held by nothing but the handle just inserted: it survives only if the insert shaded it. The readers' view of the
/// table (`lookup_in`, no lock) finds the handle too. (`fault-insert-no-shade` is no longer a control of this test: with the take-out's and the removal's barriers shading the same handle, the insert's shade is the third of three, and no schedule of this test shows its loss alone; ORG3 retired the control from the Makefile.)
#[test]
fn a_handle_inserted_under_another_harts_slice_keeps_its_object() {
    use kcore::hview::{lookup_in, FixedDir};
    use std::sync::{Arc, Barrier, Mutex};

    // (the object lock, the two tables' locks, and the lock-free views of the tables)
    let objs = Arc::new(Mutex::new(kcore::ipc::KOwned::new()));
    let dirs = [Arc::new(FixedDir::new(8)), Arc::new(FixedDir::new(8))];
    let tables = [
        Arc::new(Mutex::new(HandleTable::with_dir(
            8,
            Arc::new(kcore::handle::Growth::new()),
            dirs[0].clone(),
        ))),
        Arc::new(Mutex::new(HandleTable::with_dir(
            8,
            Arc::new(kcore::handle::Growth::new()),
            dirs[1].clone(),
        ))),
    ];
    // table 1 makes a channel and an event, sends the event's handle into the channel's far end's queue and closes it: the event is held by the message only;
    // table 0 gets the far end (a transfer, as a message would have carried it)
    let far = {
        let mut reg = objs.lock().unwrap();
        let mut t1 = tables[1].lock().unwrap();
        let (near, far) = channel_create(&mut reg.cx(), &mut t1).unwrap();
        let ev = event_create(&mut reg.cx(), &mut t1).unwrap();
        channel_write(&mut reg.cx(), &mut t1, near, b"", &[ev]).unwrap();
        let e = t1.remove_for_transfer(&mut reg.cx(), far).unwrap();
        let mut t0 = tables[0].lock().unwrap();
        t0.insert(&mut *reg, e.obj, e.rights).unwrap()
    };
    // a sweep that begins now: its roots are shaded a table at a time
    {
        let mut reg = objs.lock().unwrap();
        assert!(reg.sweep_begin_pending());
    }
    let (scanned, read) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let reader = {
        let (objs, tables, scanned, read) =
            (objs.clone(), tables.clone(), scanned.clone(), read.clone());
        std::thread::spawn(move || {
            scanned.wait(); // (table 0's roots are shaded)
            let mut reg = objs.lock().unwrap();
            let mut t0 = tables[0].lock().unwrap();
            let got =
                channel_read(&mut reg.cx(), &mut t0, far, 16, 8).expect("a message is queued");
            assert_eq!(got.handles.len(), 1);
            drop(t0);
            drop(reg);
            read.wait();
            got.handles[0]
        })
    };
    // the sweeper: table 0's slice (its own `HT`, inside the object lock), then the reader runs, then the rest
    {
        let mut reg = objs.lock().unwrap();
        let t0 = tables[0].lock().unwrap();
        for o in t0.objects_in(0, t0.slot_count()) {
            reg.cx().shade(o);
        }
    }
    scanned.wait();
    read.wait();
    let moved = reader.join().unwrap();
    {
        let mut reg = objs.lock().unwrap();
        let t1 = tables[1].lock().unwrap();
        for o in t1.objects_in(0, t1.slot_count()) {
            reg.cx().shade(o);
        }
        drop(t1);
        reg.sweep_roots_done();
        while let SweepStep::More = reg.sweep_step(1) {}
        // (the event is held by the handle the reader inserted: alive, and found with no lock)
        let t0 = tables[0].lock().unwrap();
        assert_reachable_is_alive(&reg.reg, &[&t0], "after the sweep");
        let e = lookup_in(&*dirs[0], moved).expect("the inserted handle is published");
        assert!(
            reg.cx().is_alive(e.obj),
            "the event the inserted handle names was freed"
        );
    }
}

/// SW1, a handle moves from a table the sweep has not scanned to one it
/// has, **not through a queue**: `remove_for_transfer` (the deletion barrier shades it) then `insert`. Written
/// with the sweeper's steps and the move in a fixed order on one thread: the interleaving is the test's, not a search's.
#[test]
fn a_handle_moved_between_tables_behind_the_scan_is_kept_by_the_inserts_shade() {
    let mut reg = kcore::ipc::KOwned::new();
    let mut t0 = HandleTable::new(8);
    let mut t1 = HandleTable::new(8);
    let ev = event_create(&mut reg.cx(), &mut t1).unwrap();
    assert!(reg.sweep_begin_pending());
    // table 0's roots (none yet), scanned
    for o in t0.objects_in(0, t0.slot_count()) {
        reg.cx().shade(o);
    }
    // the move, behind the scan of table 0 and ahead of the scan of table 1
    let e = t1.remove_for_transfer(&mut reg, ev).unwrap();
    let h = t0.insert(&mut reg, e.obj, e.rights).unwrap();
    for o in t1.objects_in(0, t1.slot_count()) {
        reg.cx().shade(o);
    }
    reg.sweep_roots_done();
    while let SweepStep::More = reg.sweep_step(1) {}
    assert!(
        reg.cx().is_alive(e.obj),
        "the event the moved handle names was freed (handle {h:?})"
    );
}

/// SW1, **the insert's shade is not redundant** (ORG3 review): a handle made by a *duplication* (`HandleTable::duplicate`, `process_clone_handles`: a reference
/// taken, a handle inserted, no removal and no queue) into a table the sweep has already scanned, and then the source's handle closed before the sweep scans the
/// source's table: the object is held by the new handle alone and nothing else has shaded it. Only `insert`'s shade keeps it (`fault-insert-no-shade` loses it:
/// the control in the Makefile). The interleaving is the test's own, in a fixed order on one thread.
#[test]
fn a_handle_duplicated_behind_the_scan_whose_source_is_then_closed_is_kept_by_the_inserts_shade() {
    let mut reg = kcore::ipc::KOwned::new();
    let mut t0 = HandleTable::new(8);
    let mut t1 = HandleTable::new(8);
    let ev = event_create(&mut reg.cx(), &mut t1).unwrap();
    let obj = t1.objects().next().unwrap();
    assert!(reg.sweep_begin_pending());
    // table 0's roots (none), scanned
    for o in t0.objects_in(0, t0.slot_count()) {
        reg.cx().shade(o);
    }
    // the clone: a reference and a handle in the scanned table; then the source's handle is closed (the object is held by the clone alone)
    assert!(reg.cx().retain(obj));
    t0.reserve(1).unwrap();
    let h = t0.insert(&mut reg, obj, Rights::ALL).unwrap();
    t1.close(&mut reg.cx(), ev).unwrap();
    for o in t1.objects_in(0, t1.slot_count()) {
        reg.cx().shade(o);
    }
    reg.sweep_roots_done();
    while let SweepStep::More = reg.sweep_step(1) {}
    assert!(
        reg.cx().is_alive(obj),
        "the event a duplicated handle names was freed (handle {h:?}): the insert did not shade it"
    );
}

/// KLIM6 (review M2, M3, M4): destroying an end whose queue holds thousands of messages is paid in slices of the dying list, each of bounded work: the handles the
/// messages carry (a cursor, not a walk from the front each time) and then the messages themselves (`Object::shed`), not one drop that frees them all. The
/// object count falls to nothing, nothing is owed, and no call frees more than twice the unit budget of objects.
#[test]
fn an_end_with_a_deep_queue_is_destroyed_in_bounded_slices() {
    let mut own_reg = kcore::ipc::KOwned::new();
    let mut reg = own_reg.cx();
    reg.set_caps(1 << 20, 1 << 30);
    let mut t = HandleTable::new(1 << 17);
    let (a, b) = channel_create(&mut reg, &mut t).unwrap();
    kcore::ipc::channel_set_capacity(&mut reg, &t, b, 1 << 40).unwrap();
    let ev = event_create(&mut reg, &mut t).unwrap();
    let n = 6000;
    for i in 0..n {
        if i % 100 == 0 {
            let d = t.duplicate(&mut reg, ev, Rights::SAME).unwrap();
            channel_write(&mut reg, &mut t, a, &(i as u32).to_le_bytes(), &[d]).unwrap();
        } else {
            channel_write(&mut reg, &mut t, a, b"", &[]).unwrap();
        }
    }
    t.close(&mut reg, ev).unwrap();
    t.close(&mut reg, a).unwrap();
    let before = reg.live();
    assert_eq!(
        before, 2,
        "the queue's end and the event it holds a handle of"
    );
    let _ = b;
    let (mut calls, mut pending_calls) = (0, 0);
    loop {
        let live = reg.live();
        let slices = reg.slices_paid();
        let done = t.drain_some(&mut reg, 4);
        calls += 1;
        if reg.dying().pending() {
            pending_calls += 1;
        }
        assert!(
            reg.slices_paid() - slices <= 2,
            "a call paid {} slices",
            reg.slices_paid() - slices
        );
        assert!(
            live.saturating_sub(reg.live()) <= 2 * kcore::object::RELEASE_UNITS,
            "freed more than the budget in one call"
        );
        if done && !reg.dying().pending() {
            break;
        }
        assert!(calls < 100_000, "no progress");
    }
    assert!(
        pending_calls > 40,
        "{calls} calls for {n} messages: the queue was dropped in one"
    );
    assert_eq!(reg.live(), 0);
    assert_eq!(reg.dying_owed(), (0, 0), "nothing owed");
}
