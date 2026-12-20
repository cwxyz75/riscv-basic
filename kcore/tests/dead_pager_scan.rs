//! AVR1 (OD417; was OMM1's scan): the pagers whose request channel lost its reader are listed by the close that destroyed it, and found by that close's payer. The
//! destruction that takes the reader's end tells the kernel's end, whose watch lists the pager on a stack (`Shared::pager_dead_note`: a compare-and-swap of its
//! slot's link, no lock, no allocation); the payer takes the whole stack with one swap (`pager_dead_claim`), and looks at each pager after clearing its link
//! (`pager_dead_next`), under the pager's `OBJ` (`alive` looked at and cleared in one hold). This model runs the kcore pieces that is made of, with pagers
//! created and destroyed in two jobs while their readers die and two payers reap, under shuttle.
//!
//! Checked: every pager whose reader died is found (by the reap that follows its listing), none is found twice, a destroyed pager is not found, and the stack is
//! empty at the end.
//!
//!   RUSTFLAGS="--cfg shuttle" cargo test -p kcore --release --test dead_pager_scan --target-dir target/shuttle
#![cfg(shuttle)]

use abi::rights::Rights;
use abi::Handle;
use kcore::handle::HandleTable;
use kcore::ipc::{self, KObj, Kobjs, Quota};
use kcore::job::{JobId, Jobs, Limits};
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
    let end_obj = ipc::channel_end_obj(&cx, &*tab, k).unwrap();
    let (ph, obj) = ipc::pager_object_create_in(
        &mut cx,
        &mut tab,
        (id, k, end_obj, job),
        Rights::PAGER,
        &mut Quota::uncharged(&mut jobs),
    )
    .unwrap();
    // (the watch's tag is the pager's slot: what the stack lists)
    ipc::channel_watch_peer_close(&mut cx, &*tab, k, CLOSE_PAGER, u64::from(obj.index())).unwrap();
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
    // (AVR1: the payer reaps only when its own list carries the pager's bit (`StepOut::dead_peers`, the one `call::pay` looks at), after its payment)
    let bit = cx.dying().to_words()[2] & (1u32 << CLOSE_PAGER) != 0;
    while cx.take_cleanup().is_some() {}
    if bit {
        run(w);
    }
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

/// The payer's reap (`ksys::pager::pagers_reap`): one load, the swap, then each listed pager looked at after its link was cleared.
fn run(w: &World) {
    if !w.reg.shared().pager_dead_pending() {
        return;
    }
    let mut cursor = w.reg.shared().pager_dead_claim();
    while let Some(o) = w.reg.shared().pager_dead_next(&mut cursor) {
        look(w, o);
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
    killer.join().unwrap();
    let p5 = maker.join().unwrap();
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
    assert!(!w.reg.shared().pager_dead_pending(), "the stack is empty");
    assert!(
        !found.contains_key(&ps[1].obj),
        "a destroyed pager is not found"
    );
}

#[test]
fn every_dead_pager_is_found_once() {
    let f = Arc::new(model);
    let (g, h) = (f.clone(), f.clone());
    // (T346, OD160: PCT runs of known seeds, so that `fault-pager-dead-store` is caught on every run, not on most. A seed names a run of 300 PCT schedules of this
    // model over this code, and about one seed in eleven shows the fault: when a change moves the schedules and the control is no longer caught
    // (`scripts/neg_control.sh` says so), run seeds `0..` of `PctScheduler::new_from_seed(seed, 3, 300)` with the fault and put the ones that fail here. The io-vmo-async
    // epic moved them: the one seed 0 that was here caught nothing any more, and a random search missed it in a million schedules. The no-retry epic moved them again, and the five here are the first
    // that show the fault, found by running seeds 0..300.)
    for seed in [14, 27, 44, 48, 63] {
        let h = h.clone();
        shuttle::Runner::new(
            shuttle::scheduler::PctScheduler::new_from_seed(seed, 3, 300),
            Default::default(),
        )
        .run(move || h());
    }
    shuttle::check_random(move || f(), 1000);
    shuttle::check_pct(move || g(), 1000, 3);
}
