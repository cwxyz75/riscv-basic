//! The whole-graph sweep (MM10, `kcore::sweep::Sweep`) over the registry's shared part alone, under the checkers (ORG3, pair P21; INVARIANTS SW1): the sweep's
//! state is the collector's, a [`Cx`] of shared references is all it runs over (no registry lock, no owner), and the only state it shares with the calls is the
//! mark word of each cell, written by compare-and-swap: a **barrier that only greys** (`Shared::shade`: the cell's mark goes to `epoch | GREY` and the grey is
//! counted) is the whole of what keeps a handle that moves from a queue to a table while the sweep marks.
//!
//! The graph is `inflight_concurrency`'s: the reader's table holds `qb`; `cb` waits in `qb`'s queue and `xa` in `cb`'s. The sweep is begun with its roots
//! pending and scans the three tables' roots (each under its table's mutex, the stand-in for `HT` and for the grace period the kernel waits out); once it has
//! them the reader reads `cb` out of `qb` and then `xa` out of `cb` into its table, and the writer moves an event out of its table into a queue its table
//! names, while the sweep follows `qb`. After every interleaving, with the sweep finished and its owed references paid: nothing a table names is freed, no
//! slot is left grey, and every live object's in-flight count is the number of queued entries that name it.
//!
//! A maker thread creates objects, closes handles and moves a handle between tables while the sweep marks and frees, with nothing holding the sweep back: an object
//! made after the sweep began and held by a queue alone is kept by its born mark, a closed one is freed by count, and a handle moved to a table the roots walk has
//! passed is kept by the removal's and the insert's barriers.
//!
//! Negative controls: `fault-born-white` (an object made while a sweep marks is made white: the event in the maker's queue is freed); `fault-shade-no-grey` (`Shared::shade` marks nothing while a sweep marks, so the marker never learns of a handle that moved after
//! its object's holder was followed): some interleaving frees an object a table holds, and the test fails (`scripts/neg_control.sh`).
//!
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test sweep_concurrency
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --features fault-shade-no-grey --test sweep_concurrency
#![cfg(shuttle)]

use abi::Handle;
use kcore::dying::Dying;
use kcore::handle::HandleTable;
use kcore::ipc::{channel_create, channel_write_from, event_create, hot, Kobjs};
use kcore::job::Jobs;
use kcore::object::{Cx, ObjId, Reach, Shared, SweepStep};
use kcore::observe::{Answer, View};
use kcore::sweep::Sweep;
use kcore::sync::{AtomicBool, Ordering};
use kcore::timer::TimerSet;
use std::collections::BTreeMap;
use std::sync::Arc;

use shuttle::{sync::Mutex, thread};

fn read_one(shared: &Shared<kcore::ipc::KObj>, table: &mut HandleTable, ch: Handle) -> Handle {
    let timers = TimerSet::new();
    let mut jobs = Jobs::new();
    let mut ans = Answer::new();
    ans.fit(shared).unwrap();
    let mut view = View::new(shared, &timers, &mut ans);
    let got = hot::channel_read(
        &mut view,
        table,
        ch,
        None,
        (64, 4),
        &mut jobs,
        (|_: &[u8]| Ok(()), |_: &[Handle]| Ok(())),
        &mut |_| {},
    )
    .unwrap();
    got.handles[0]
}

/// The objects every queue names, with their entries.
fn queued(reg: &kcore::object::Registry<kcore::ipc::KObj>) -> BTreeMap<ObjId, u32> {
    let mut q: BTreeMap<ObjId, u32> = BTreeMap::new();
    for &id in reg.live_ids().iter() {
        reg.with_obj(id, |o| {
            use kcore::object::Object;
            o.held(&mut |r| *q.entry(r).or_default() += 1);
        });
    }
    q
}

fn model() {
    let mut reg = kcore::ipc::KOwned::new();
    reg.cx().obs_enable().unwrap();
    let mut jobs = Jobs::new();
    let mut setup = HandleTable::new(16);
    let (qa, qb) = channel_create(&mut reg.cx(), &mut setup).unwrap();
    let (ca, cb) = channel_create(&mut reg.cx(), &mut setup).unwrap();
    let (xa, xb) = channel_create(&mut reg.cx(), &mut setup).unwrap();
    channel_write_from(&mut reg.cx(), &mut setup, ca, b"", &[xa], &mut jobs, None).unwrap();
    channel_write_from(&mut reg.cx(), &mut setup, qa, b"", &[cb], &mut jobs, None).unwrap();
    setup.close(&mut reg.cx(), ca).unwrap();
    setup.close(&mut reg.cx(), xb).unwrap();
    // (the reader's table takes qb; the writer's has a pair and an event of its own)
    let mut rtable = HandleTable::new(16);
    let e = setup.remove_for_transfer(&mut reg, qb).unwrap();
    let qb = rtable.insert(&mut reg, e.obj, e.rights).unwrap();
    let mut wtable = HandleTable::new(16);
    let (wa, _wb) = channel_create(&mut reg.cx(), &mut wtable).unwrap();
    // (KLIM15: the maps of an end hold no block until its first message, which is the full path's; the writer's hot write below goes to `_wb`'s queue, so that end
    // has had one, an empty message that stays queued)
    channel_write_from(&mut reg.cx(), &mut wtable, wa, b"", &[], &mut jobs, None).unwrap();
    let ev = event_create(&mut reg.cx(), &mut wtable).unwrap();
    let mtable = HandleTable::new(16);
    let shared = reg.shared().clone();
    let reg = Arc::new(Mutex::new(reg));
    let mtable = Arc::new(Mutex::new(mtable));
    let setup = Arc::new(Mutex::new(setup));
    let rtable = Arc::new(Mutex::new(rtable));
    let wtable = Arc::new(Mutex::new(wtable));
    // (the reader starts its reads when the pass has its roots: the window the barrier is for; without the gate the reads are almost always over
    // before the gather is)
    let rooted = Arc::new(AtomicBool::new(false));
    let rooted2 = rooted.clone();
    // (and the pass follows `cb` once the reader has it: what is left to race is the take-out of `xa` against the flood's look at `cb`'s queue)
    let first = Arc::new(AtomicBool::new(false));

    let collector = {
        let shared = shared.clone();
        let rooted = rooted.clone();
        let first = first.clone();
        let tables = [
            setup.clone(),
            rtable.clone(),
            wtable.clone(),
            mtable.clone(),
        ];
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
            // (the roots: each table's objects, shaded under the table's lock, as the kernel's walk does under its `HT`)
            for t in &tables {
                for o in t.lock().unwrap().objects() {
                    sw.shade_root(&shared, o);
                }
            }
            sw.roots_done();
            rooted.store(true, Ordering::SeqCst);
            let mut n = 0;
            loop {
                if let SweepStep::Done(_) = sw.step(&mut cx, 1) {
                    break;
                }
                // (the sweep follows `cb` only after the reader has taken it out: what is left to race is the take-out against the marker's look at `qb`)
                if n == 0 {
                    while !first.load(Ordering::SeqCst) {
                        thread::yield_now();
                    }
                }
                n += 1;
                assert!(n < 400, "a sweep does not end");
                thread::yield_now();
            }
            let mut m = 0;
            while !cx.release_step(kcore::object::RELEASE_UNITS) {
                m += 1;
                assert!(m < 1000);
            }
        })
    };
    let reader = {
        let shared = shared.clone();
        let first = first.clone();
        let rtable = rtable.clone();
        thread::spawn(move || {
            while !rooted.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            let cb = read_one(&shared, &mut rtable.lock().unwrap(), qb);
            first.store(true, Ordering::SeqCst);
            let _xa = read_one(&shared, &mut rtable.lock().unwrap(), cb);
        })
    };
    let writer = {
        let shared = shared.clone();
        let wtable = wtable.clone();
        thread::spawn(move || {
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
                None,
            )
            .unwrap();
        })
    };
    // the maker: creates and closes objects and moves a handle between tables while the sweep marks and frees, with nothing holding the sweep back (the ticket's
    // create, close and move traffic): an object made after the sweep began is born marked (the table that keeps it was scanned before), a closed one is freed by
    // count and its slot may be made again at once (`doom_slot`'s recheck of the mark under the slot lock), and a handle moved to a table the roots walk has passed
    // is kept by the removal's and the insert's barriers
    let maker = {
        let (reg, mtable, wtable) = (reg.clone(), mtable.clone(), wtable.clone());
        let rooted = rooted2;
        thread::spawn(move || {
            while !rooted.load(Ordering::SeqCst) {
                thread::yield_now();
            }
            let make = || {
                let mut r = reg.lock().unwrap();
                let mut t = mtable.lock().unwrap();
                event_create(&mut r.cx(), &mut t).unwrap()
            };
            let close = |e: Handle| {
                let mut r = reg.lock().unwrap();
                let mut t = mtable.lock().unwrap();
                t.close(&mut r.cx(), e).unwrap();
            };
            let e = make();
            thread::yield_now();
            close(e);
            thread::yield_now();
            // (made after the roots: a pair in the table the roots walk has passed, and an event written into one end's queue and its handle closed, so that the event
            // is held by that queue alone and the marker has not followed the queue: only its born mark keeps it, and the queue's end `mb` stays in the table)
            let mb = {
                let mut r = reg.lock().unwrap();
                let mut t = mtable.lock().unwrap();
                let (ma, mb) = channel_create(&mut r.cx(), &mut t).unwrap();
                let ev = event_create(&mut r.cx(), &mut t).unwrap();
                let mut jobs = Jobs::new();
                channel_write_from(&mut r.cx(), &mut t, ma, b"", &[ev], &mut jobs, None).unwrap();
                t.close(&mut r.cx(), ma).unwrap();
                mb
            };
            thread::yield_now();
            let e = make();
            close(e);
            thread::yield_now();
            let moved = make();
            thread::yield_now();
            // (moved to the writer's table: out of one and into another, not through a queue)
            let mut r = reg.lock().unwrap();
            let mut t = mtable.lock().unwrap();
            let ent = t.remove_for_transfer(&mut *r, moved).unwrap();
            drop(t);
            drop(r);
            thread::yield_now();
            let mut r = reg.lock().unwrap();
            let mut w = wtable.lock().unwrap();
            w.insert(&mut *r, ent.obj, ent.rights).unwrap();
            mb
        })
    };
    collector.join().unwrap();
    let mb = maker.join().unwrap();
    reader.join().unwrap();
    writer.join().unwrap();
    // (the event the maker wrote into `mb`'s queue is read out into the table, where the check below finds it alive: whatever the sweep did, it kept it)
    let _ev = read_one(&shared, &mut mtable.lock().unwrap(), mb);
    let mut reg = reg.lock().unwrap();
    for t in [&setup, &rtable, &wtable, &mtable] {
        for o in t.lock().unwrap().objects() {
            assert!(
                reg.is_alive(o),
                "SW1: a pass freed {o:?}, which a table names"
            );
        }
    }
    let q = queued(&reg);
    let shared = reg.shared();
    for &id in reg.live_ids().iter() {
        assert_eq!(
            shared.infl(id),
            q.get(&id).copied().unwrap_or(0),
            "IF1: the in-flight count of {id:?} is not its queued entries"
        );
    }
    assert_eq!(shared.greys(), 0, "a sweep ends with no grey slot");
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

fn explore(f: impl Fn() + Send + Sync + 'static) {
    let f = Arc::new(f);
    let g = f.clone();
    let h = f.clone();
    // (`fault-shade-no-grey`: the first three; `fault-born-white`: the last)
    known_schedules(
        move || h(),
        &[
            12808861281962114806,
            3748355142661758947,
            12497762052480302256,
            4722235172631712984,
        ],
    );
    shuttle::check_random(move || f(), 2000);
    shuttle::check_pct(move || g(), 3000, 3);
}

#[test]
fn a_sweep_over_shared_state_beside_reads_and_writes_frees_nothing_held() {
    explore(model);
}
