//! IPK4: the marker follows a queue in slices (`Object::held_slice`: at most `HELD_SLICE_MSGS` messages with handles a unit, the cursor a message serial), under the
//! checker, while a hot read takes messages out of the queue (behind the cursor, ahead of it) and a hot write puts one on its end between two slices.
//! INVARIANTS SW1: a message that came into the queue after the pass began was shaded at its send, one taken out at its read, so a cursor that passes before or after
//! the change loses nothing: after every interleaving, with the sweep finished, nothing a table names is freed, no slot is left grey, and every live object's in-flight
//! count is the number of queued entries that name it.
//!
//! The queue holds 300 messages, each carrying an event that nothing else holds (two slices: 256 and 44). The collector holds back after its first slice until the
//! reader has taken some messages out and the writer has put one on, so the change is made exactly between the slices.
//!
//! Negative controls: `fault-takeout-no-shade` (a message read from ahead of the cursor, whose handles go to a table the roots walk has passed, is not shaded) and
//! `fault-copy-no-barrier`, shared with `inflight_concurrency`.
//!
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test slice_concurrency
#![cfg(shuttle)]

use abi::Handle;
use kcore::dying::Dying;
use kcore::handle::HandleTable;
use kcore::ipc::{channel_create, channel_write_from, event_create, hot};
use kcore::job::Jobs;
use kcore::object::{Cx, ObjId, Reach, SweepStep};
use kcore::observe::{Answer, View};
use kcore::sweep::Sweep;
use kcore::sync::{AtomicBool, Ordering};
use kcore::timer::TimerSet;
use std::collections::BTreeMap;
use std::sync::Arc;

use shuttle::{sync::Mutex, thread};

const MESSAGES: usize = 300;

fn model() {
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut jobs = Jobs::new();
    let mut setup = HandleTable::new(1024);
    let (qa, qb) = channel_create(&mut reg.cx(), &mut setup).unwrap();
    kcore::ipc::channel_set_capacity(&mut reg.cx(), &mut setup, qb, 1 << 40).unwrap();
    for _ in 0..MESSAGES {
        let e = event_create(&mut reg.cx(), &mut setup).unwrap();
        channel_write_from(&mut reg.cx(), &mut setup, qa, b"", &[e], &mut jobs, None).unwrap();
    }
    // (the reader's table takes the queue's end, the writer's the other end and an event)
    let mut rtable = HandleTable::new(1024);
    let e = setup.remove_for_transfer(&mut reg, qb).unwrap();
    let qb = rtable.insert(&mut reg, e.obj, e.rights).unwrap();
    let mut wtable = HandleTable::new(16);
    let e = setup.remove_for_transfer(&mut reg, qa).unwrap();
    let wa = wtable.insert(&mut reg, e.obj, e.rights).unwrap();
    let ev = event_create(&mut reg.cx(), &mut wtable).unwrap();
    let shared = reg.shared().clone();
    let reg = Arc::new(Mutex::new(reg));
    let rtable = Arc::new(Mutex::new(rtable));
    let wtable = Arc::new(Mutex::new(wtable));
    let setup = Arc::new(Mutex::new(setup));
    let rooted = Arc::new(AtomicBool::new(false));
    let first = Arc::new(AtomicBool::new(false));
    let changed = Arc::new(AtomicBool::new(false));
    let changes = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let collector = {
        let (shared, rooted, first, changed) = (
            shared.clone(),
            rooted.clone(),
            first.clone(),
            changed.clone(),
        );
        let tables = [setup.clone(), rtable.clone(), wtable.clone()];
        thread::spawn(move || {
            let timers = TimerSet::new();
            let reach = Reach {
                shared: &shared,
                timers: &timers,
                ledger: None,
                bracket: None,
            };
            let mut dying = Dying::new();
            let mut ans = Answer::new();
            ans.fit(&shared).unwrap();
            let mut cx = Cx {
                reach: &reach,
                dying: &mut dying,
                ans: &mut ans,
            };
            let mut sw = Sweep::new();
            assert!(sw.begin_pending(&shared));
            for t in &tables {
                for o in t.lock().unwrap().objects() {
                    sw.shade_root(&shared, o);
                }
            }
            sw.roots_done();
            rooted.store(true, Ordering::SeqCst);
            let mut n = 0;
            let mut gated = false;
            loop {
                let v0 = shared.held_visits();
                if let SweepStep::Done(_) = sw.step(&mut cx, 1) {
                    break;
                }
                // (after the slice that followed the queue's first 256 messages: the change is made before the second)
                if !gated && shared.held_visits() - v0 >= 256 {
                    gated = true;
                    first.store(true, Ordering::SeqCst);
                    while !changed.load(Ordering::SeqCst) {
                        thread::yield_now();
                    }
                }
                n += 1;
                assert!(n < 2000, "a sweep does not end");
                thread::yield_now();
            }
            let mut m = 0;
            while !cx.release_step(kcore::object::RELEASE_UNITS) {
                m += 1;
                assert!(m < 1000);
            }
        })
    };
    // the reader takes messages out of the queue: the oldest ones, behind the cursor (which has passed 256) and, the last few of its reads, ahead of it
    let reader = {
        let (shared, rtable, rooted, first, changed, changes) = (
            shared.clone(),
            rtable.clone(),
            rooted.clone(),
            first.clone(),
            changed.clone(),
            changes.clone(),
        );
        thread::spawn(move || {
            while !rooted.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            let timers = TimerSet::new();
            let mut jobs = Jobs::new();
            let mut take = |k: usize| {
                for _ in 0..k {
                    let mut ans = Answer::new();
                    ans.fit(&shared).unwrap();
                    let mut view = View::new(&shared, &timers, &mut ans);
                    let _ = hot::channel_read(
                        &mut view,
                        &mut rtable.lock().unwrap(),
                        qb,
                        None,
                        (64, 4),
                        &mut jobs,
                        (|_: &[u8]| Ok(()), |_: &[Handle]| Ok(())),
                        &mut |_| {},
                    )
                    .unwrap();
                }
            };
            // (some before the first slice is over, some between the slices)
            take(2);
            while !first.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            // (the cursor stands at the 257th message: these go behind it and, the last few, are ahead of it)
            take(260);
            if changes.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                changed.store(true, Ordering::SeqCst);
            }
        })
    };
    let writer = {
        let (shared, wtable, first, changed, changes) = (
            shared.clone(),
            wtable.clone(),
            first.clone(),
            changed.clone(),
            changes.clone(),
        );
        thread::spawn(move || {
            while !first.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            let timers = TimerSet::new();
            let mut jobs = Jobs::new();
            let mut ans = Answer::new();
            ans.fit(&shared).unwrap();
            let mut view = View::new(&shared, &timers, &mut ans);
            hot::channel_write(
                &mut view,
                &mut wtable.lock().unwrap(),
                wa,
                b"e".to_vec(),
                &[ev],
                &mut jobs,
            )
            .unwrap();
            if changes.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                changed.store(true, Ordering::SeqCst);
            }
        })
    };
    collector.join().unwrap();
    reader.join().unwrap();
    writer.join().unwrap();
    let mut reg = reg.lock().unwrap();
    for t in [&setup, &rtable, &wtable] {
        for o in t.lock().unwrap().objects() {
            assert!(
                reg.is_alive(o),
                "SW1: a pass freed {o:?}, which a table names"
            );
        }
    }
    let mut q: BTreeMap<ObjId, u32> = BTreeMap::new();
    for &id in reg.live_ids().iter() {
        reg.with_obj(id, |o| {
            use kcore::object::Object;
            o.held(&mut |r| *q.entry(r).or_default() += 1);
        });
    }
    let shared = reg.shared();
    for &id in reg.live_ids().iter() {
        assert_eq!(
            shared.infl(id),
            q.get(&id).copied().unwrap_or(0),
            "IF1: the in-flight count of {id:?} is not its queued entries"
        );
    }
    assert_eq!(shared.greys(), 0, "a sweep ends with no grey slot");
    // (every event the queue holds is alive: all of them, whoever holds them now)
    assert_eq!(
        reg.live_ids()
            .iter()
            .filter(
                |&&id| reg.with_obj(id, |o| matches!(o, kcore::ipc::KObj::Event(_))) == Some(true)
            )
            .count(),
        MESSAGES + 1,
        "an event the queue holds was freed"
    );
}

#[test]
fn a_sweep_following_a_queue_in_slices_loses_nothing_a_read_and_a_write_change() {
    let f = Arc::new(model);
    let g = f.clone();
    shuttle::check_random(move || f(), 300);
    shuttle::check_pct(move || g(), 300, 3);
}
