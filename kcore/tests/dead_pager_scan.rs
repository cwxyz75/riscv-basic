//! OMM1 (owner answer 1, LA5 review M4): the scan that finds the pagers whose request channel lost its reader, off every call's tail. The registry counts the
//! deaths of watched peers (`Shared::dead_peers_take`, a swap); the memory worker's run (`ksys::pager::pager_deaths_run`) swaps the count and, when it was not
//! 0, walks every job's list of pagers (`Jobs::pager_next`: a few at a time under one job's lock, let go before each pager's `OBJ` is taken) and kills each
//! live pager whose end's peer has closed, under the pager's `OBJ` (`alive` looked at and cleared in one hold); a waiter's 10 ms tick does the same for its
//! own pager. This model runs the kcore pieces the run is made of, with pagers created and destroyed in two jobs while their readers die and the scan and a
//! tick run, under shuttle.
//!
//! Checked: every pager whose reader died is found (by the run that follows its count's bump, or by the tick), and none is found twice.
//! Negative control (must FAIL): `--features fault-dead-peers-store`, the counter read and then cleared with a store, not swapped: a death between the two
//! is lost, and the last run finds nothing to walk.
//!
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test dead_pager_scan --target-dir target/shuttle
#![cfg(shuttle)]

use abi::rights::Rights;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::{self, KObj, Kobjs, Quota};
use kcore::job::{JobId, Jobs, Limits, PressureCursor};
use kcore::object::{ObjId, Registry, CLOSE_PAGER};
use kcore::observe::Section;
use shuttle::sync::Mutex;
use shuttle::thread;
use std::collections::BTreeMap;
use std::sync::Arc;

struct World {
    reg: Registry<KObj>,
    jobs: Jobs,
    /// Every handle (the kernel's ends, the readers' ends, the pagers'), as one table under its lock (`HT`).
    tab: Mutex<HandleTable>,
    /// How many times each pager was found dead.
    found: Mutex<BTreeMap<ObjId, u32>>,
}

/// One pager: its handle, its reader's end, its object.
#[derive(Clone, Copy)]
struct P {
    ph: Handle,
    user: Handle,
    obj: ObjId,
}

/// A pager of `job`: the request channel (the kernel's end watched for its peer's close), the pager's object, listed under its job.
fn make(w: &World, job: JobId, id: u64) -> P {
    let mut sec = Section::new();
    let mut cx = Kobjs::new(&w.reg, &mut sec);
    let mut jobs = w.jobs.clone();
    let mut tab = w.tab.lock().unwrap();
    let (k, user) =
        ipc::channel_create_in(&mut cx, &mut tab, &mut Quota::uncharged(&mut jobs)).unwrap();
    ipc::channel_watch_peer_close(&mut cx, &*tab, k, CLOSE_PAGER, id).unwrap();
    let end_obj = ipc::channel_end_obj(&cx, &*tab, k).unwrap();
    let (ph, obj) = ipc::pager_object_create_in(
        &mut cx,
        &mut tab,
        (id, k, end_obj, job),
        Rights::PAGER,
        &mut Quota::uncharged(&mut jobs),
    )
    .unwrap();
    drop(tab);
    w.jobs.pager_reserve(job).unwrap();
    w.jobs.pager_add(job, obj);
    P { ph, user, obj }
}

/// The reader of pager `p` closes its end (its destruction bumps the count, in the take that tells the kernel's end).
fn kill(w: &World, p: P) {
    let mut sec = Section::new();
    let mut cx = Kobjs::new(&w.reg, &mut sec);
    let _ = w.tab.lock().unwrap().close(&mut cx, p.user);
    while cx.take_cleanup().is_some() {}
}

/// The last handle to pager `p` goes: its body leaves its job's list and its kernel end is closed (`pager_destroyed`).
fn destroy(w: &World, p: P) {
    let mut sec = Section::new();
    let mut cx = Kobjs::new(&w.reg, &mut sec);
    let _ = w.tab.lock().unwrap().close(&mut cx, p.ph);
    while let Some(o) = cx.take_cleanup() {
        if let KObj::Pager(b) = o {
            w.jobs.pager_remove(b.job, p.obj);
            let _ = w.tab.lock().unwrap().close(&mut cx, b.end);
            while cx.take_cleanup().is_some() {}
        }
    }
}

/// A death found: under the pager's `OBJ`, its life looked at and cleared in one hold (`pager_died`), counted once.
fn kill_pager(w: &World, obj: ObjId) {
    let died = ipc::with_pager(&w.reg, obj, |p| {
        let was = p.alive;
        p.alive = false;
        was
    });
    if died == Some(true) {
        *w.found.lock().unwrap().entry(obj).or_insert(0) += 1;
    }
}

/// A pager's look at its end (the tick's, and the run's for each pager): under its `OBJ` its life and end, let go; then one take of the end's.
fn look(w: &World, obj: ObjId) {
    let end = ipc::with_pager(&w.reg, obj, |p| p.alive.then_some(p.end_obj)).flatten();
    if let Some(end) = end {
        if ipc::channel_end_closed(&w.reg, end) {
            kill_pager(w, obj);
        }
    }
}

/// The memory worker's run: the swap, then the walk of every job's pagers.
fn run(w: &World) {
    if w.reg.shared().dead_peers_take(CLOSE_PAGER) == 0 {
        return;
    }
    let mut cursor = PressureCursor::start();
    loop {
        let mut batch = [ObjId::NONE; 16];
        let n = w.jobs.pager_next(&mut cursor, &mut batch);
        if n == 0 && cursor.ended() {
            return;
        }
        for &o in batch.iter().take(n) {
            look(w, o);
        }
    }
}

fn model() {
    let jobs = Jobs::new();
    let b = jobs.create(JobId::ROOT, Limits::UNLIMITED).unwrap();
    let w = Arc::new(World {
        reg: Registry::new(),
        jobs,
        tab: Mutex::new(HandleTable::new(64)),
        found: Mutex::new(BTreeMap::new()),
    });
    let ps: Vec<P> = (0..4)
        .map(|i| make(&w, if i % 2 == 0 { JobId::ROOT } else { b }, i + 1))
        .collect();
    let killer = {
        let (w, ps) = (w.clone(), ps.clone());
        thread::spawn(move || {
            for i in [0usize, 2, 3] {
                kill(&w, ps[i]);
            }
        })
    };
    let maker = {
        let (w, ps) = (w.clone(), ps.clone());
        thread::spawn(move || {
            destroy(&w, ps[1]);
            let p = make(&w, b, 5);
            kill(&w, p);
            p
        })
    };
    let scanner = {
        let w = w.clone();
        thread::spawn(move || {
            for _ in 0..3 {
                run(&w);
                thread::yield_now();
            }
        })
    };
    // a waiter of pager 3's, on its tick
    look(&w, ps[3].obj);
    killer.join().unwrap();
    let p5 = maker.join().unwrap();
    scanner.join().unwrap();
    // (the run the last death queued)
    run(&w);
    let found = w.found.lock().unwrap().clone();
    for (o, n) in &found {
        assert_eq!(*n, 1, "{o:?} found {n} times");
    }
    for p in [ps[0], ps[2], ps[3], p5] {
        assert_eq!(
            found.get(&p.obj),
            Some(&1),
            "a pager whose reader died was not found"
        );
    }
    assert!(
        !found.contains_key(&ps[1].obj),
        "a destroyed pager is not found"
    );
}

#[test]
fn every_dead_pager_is_found_once() {
    let f = Arc::new(model);
    let (g, h) = (f.clone(), f.clone());
    shuttle::Runner::new(
        shuttle::scheduler::PctScheduler::new_from_seed(0, 3, 300),
        Default::default(),
    )
    .run(move || h());
    shuttle::check_random(move || f(), 1000);
    shuttle::check_pct(move || g(), 1000, 3);
}
